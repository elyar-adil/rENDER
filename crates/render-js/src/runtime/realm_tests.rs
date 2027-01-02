//! Multiple realms (ECMA-262 9.3, `CreateRealm`) and the `ShadowRealm` proposal
//! built on them: separate globals and intrinsics on one heap, calls that run
//! in the callee's realm, and the wrapping of values across a realm boundary.

use super::ModuleLoader;
use crate::{CompiledScript, JsError, JsRuntime, RealmId, RuntimeLimits};
use render_dom::Dom;
use render_html::parse_document;

fn page() -> (Dom, JsRuntime) {
    let dom = parse_document("<!doctype html><html><body></body></html>").dom;
    let runtime = JsRuntime::new(&dom);
    (dom, runtime)
}

/// Runs `source` as a script in the main realm and returns its completion as text.
fn run(dom: &mut Dom, runtime: &mut JsRuntime, source: &str) -> String {
    runtime
        .execute(dom, source)
        .map(|outcome| outcome.value.to_js_string().to_lossy())
        .unwrap_or_else(|error| panic!("{source}\n=> {error}"))
}

/// Runs `source` as a script in `realm`, as a host function of that realm does.
fn run_in(dom: &mut Dom, runtime: &mut JsRuntime, realm: RealmId, source: &str) -> String {
    let script = CompiledScript::compile(source, &RuntimeLimits::default())
        .unwrap_or_else(|error| panic!("{source}\n=> {error}"));
    runtime
        .with_realm(realm, |runtime| runtime.execute_nested(dom, &script))
        .map(|outcome| outcome.value.to_js_string().to_lossy())
        .unwrap_or_else(|error| panic!("{source}\n=> {error}"))
}

#[test]
fn a_created_realm_has_a_global_object_of_its_own() {
    let (mut dom, mut runtime) = page();
    run(&mut dom, &mut runtime, "var mine = 1;");
    let other = runtime.create_realm(&mut dom);

    assert_eq!(
        run_in(&mut dom, &mut runtime, other, "typeof mine"),
        "undefined"
    );
    assert_eq!(
        run_in(&mut dom, &mut runtime, other, "var mine = 2; mine"),
        "2"
    );
    assert_eq!(run(&mut dom, &mut runtime, "mine"), "1");
    assert_eq!(
        run_in(
            &mut dom,
            &mut runtime,
            other,
            "globalThis.globalThis === globalThis"
        ),
        "true"
    );
}

#[test]
fn a_created_realm_has_the_ecmascript_globals_and_no_browser_globals() {
    let (mut dom, mut runtime) = page();
    let other = runtime.create_realm(&mut dom);

    assert_eq!(
        run_in(
            &mut dom,
            &mut runtime,
            other,
            "[typeof Array, typeof Symbol, typeof ShadowRealm, typeof document, typeof fetch, typeof localStorage, typeof console].join()"
        ),
        "function,function,function,undefined,undefined,undefined,undefined"
    );
}

#[test]
fn intrinsics_are_distinct_per_realm_and_a_call_runs_in_the_callee_realm() {
    let (mut dom, mut runtime) = page();
    let other = runtime.create_realm(&mut dom);
    run_in(
        &mut dom,
        &mut runtime,
        other,
        "globalThis.make = function () { return []; };
         globalThis.isOther = function (value) { return Object.getPrototypeOf(value) === Array.prototype; };",
    );
    let make = runtime
        .with_realm(other, |runtime| runtime.realm().global("make"))
        .expect("make is defined in the other realm");
    let is_other = runtime
        .with_realm(other, |runtime| runtime.realm().global("isOther"))
        .expect("isOther is defined in the other realm");
    runtime.realm.set_global("make", make);
    runtime.realm.set_global("isOther", is_other);

    // The array is made by code of the other realm, so it has that realm's prototype.
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "[make() instanceof Array, isOther(make())].join()"
        ),
        "false,true"
    );
}

#[test]
fn a_shadow_realm_evaluates_source_and_wraps_what_crosses_back() {
    let (mut dom, mut runtime) = page();
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "var r = new ShadowRealm();
             var doubled = r.evaluate('(x) => x * 2');
             [r.evaluate('1 + 1'), typeof doubled, doubled(21), Object.prototype.toString.call(r),
              r.evaluate('var declared = 5; declared')].join()"
        ),
        "2,function,42,[object ShadowRealm],5"
    );
}

#[test]
fn a_shadow_realm_reports_failures_as_the_callers_errors() {
    let (mut dom, mut runtime) = page();
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "var r = new ShadowRealm();
             function kind(source) {
               try { r.evaluate(source); return 'none'; }
               catch (error) { return error instanceof SyntaxError ? 'SyntaxError' : error instanceof TypeError ? 'TypeError' : 'other'; }
             }
             [kind('...'), kind('throw 42'), kind('globalThis'), kind(\"'use strict'; eval('var public = 1')\"), kind(1)].join()"
        ),
        "SyntaxError,TypeError,TypeError,TypeError,TypeError"
    );
}

/// Runs queued jobs until none remain, as a host's microtask checkpoint does.
fn drain(dom: &mut Dom, runtime: &mut JsRuntime) {
    loop {
        let pending = runtime.take_pending_microtasks();
        if pending.is_empty() {
            return;
        }
        for microtask in pending {
            runtime
                .invoke_microtask(dom, microtask)
                .expect("queued job runs");
        }
    }
}

/// A loader over an in-memory module table; specifiers are the table's keys.
#[derive(Debug)]
struct TableLoader(std::collections::BTreeMap<&'static str, &'static str>);

impl ModuleLoader for TableLoader {
    fn load(
        &mut self,
        _referrer: &str,
        specifier: &str,
        _attributes: &[(String, String)],
    ) -> Result<(String, CompiledScript), JsError> {
        let Some(source) = self.0.get(specifier) else {
            return Err(JsError::type_error(format!(
                "{specifier} is not in the table"
            )));
        };
        let script = CompiledScript::compile_module(source, &RuntimeLimits::default())?;
        Ok((specifier.to_owned(), script))
    }
}

fn table_loader(runtime: &mut JsRuntime) {
    let modules = [
        ("dep.js", "export var x = 1; export default 42;"),
        ("throws.js", "throw new Error('module body');"),
        (
            "cycle.js",
            "export var v = 7; export { v as again } from 'cycle.js';",
        ),
    ]
    .into_iter()
    .collect();
    runtime.set_module_loader(Box::new(TableLoader(modules)));
}

#[test]
fn dynamic_import_settles_with_the_namespace_of_the_loaded_module() {
    let (mut dom, mut runtime) = page();
    table_loader(&mut runtime);
    run(
        &mut dom,
        &mut runtime,
        "var seen = [];
         import('dep.js').then(ns => seen.push(ns.x, ns.default));
         import('missing.js').catch(error => seen.push(error instanceof TypeError));
         import('throws.js').catch(error => seen.push(error instanceof Error));
         import('cycle.js').then(ns => seen.push(ns.again));",
    );
    drain(&mut dom, &mut runtime);
    // A module that cannot be loaded rejects inside the `import()` call
    // (ContinueDynamicImport's abrupt completion), so its reaction is queued
    // first. A loaded module continues in a job (`PerformPromiseThen` on the
    // load promise), so the `then` reactions follow in order of their jobs.
    assert_eq!(
        run(&mut dom, &mut runtime, "seen.join()"),
        "true,1,42,true,7"
    );
}

#[test]
fn shadow_realm_import_value_loads_into_the_shadow_realm_and_wraps_the_export() {
    let (mut dom, mut runtime) = page();
    table_loader(&mut runtime);
    run(
        &mut dom,
        &mut runtime,
        "var r = new ShadowRealm(); var seen = [];
         r.importValue('dep.js', 'x').then(value => seen.push(value));
         r.importValue('dep.js', 'missing').catch(error => seen.push(error instanceof TypeError));
         r.importValue('throws.js', 'x').catch(error => seen.push(error instanceof TypeError));",
    );
    drain(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "seen.join()"), "1,true,true");
}

#[test]
fn a_wrapped_function_carries_arguments_in_and_results_out() {
    let (mut dom, mut runtime) = page();
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "var r = new ShadowRealm();
             var callsBack = r.evaluate('(f) => f(() => 7)');
             var identity = r.evaluate('(f) => f');
             [callsBack(function (g) { return g(); }), identity(function () {}) instanceof Function].join()"
        ),
        "7,true"
    );
}

#[test]
fn regexp_legacy_accessors_require_their_own_intrinsic_and_do_not_share_state() {
    let (mut dom, mut runtime) = page();
    run(&mut dom, &mut runtime, "/(a)/.test('a')");
    let other = runtime.create_realm(&mut dom);
    assert_eq!(run_in(&mut dom, &mut runtime, other, "RegExp.input"), "");
    run_in(&mut dom, &mut runtime, other, "/(b)/.test('b')");
    assert_eq!(run(&mut dom, &mut runtime, "RegExp.input"), "a");
    assert_eq!(run_in(&mut dom, &mut runtime, other, "RegExp.input"), "b");
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            r"
        const original = RegExp;
        const d = Object.getOwnPropertyDescriptor(original, 'input');
        let ok = true;
        for (const bad of [null, undefined, /x/, {}, class Child extends RegExp {}]) {
            try { d.get.call(bad); ok = false; } catch(e) { ok = ok && e instanceof TypeError; }
            try { d.set.call(bad, 'wrong'); ok = false; } catch(e) { ok = ok && e instanceof TypeError; }
        }
        globalThis.RegExp = {};
        d.set.call(original, 'still-valid');
        ok && d.get.call(original) === 'still-valid'
    "
        ),
        "true"
    );
}

#[test]
fn constructor_prototypes_follow_new_target_and_its_original_realm() {
    let (mut dom, mut runtime) = page();
    let other = runtime.create_realm(&mut dom);
    let global = runtime.realm.global_of(other);
    runtime
        .realm
        .set_global("other", crate::JsValue::Object(global));
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            r"
            var original = [other.Object.prototype, other.Array.prototype,
                other.Number.prototype, other.String.prototype, other.Boolean.prototype,
                other.Date.prototype, other.ArrayBuffer.prototype,
                other.SharedArrayBuffer.prototype, other.DataView.prototype];
            var fn = new other.Function();
            fn.prototype = null;
            var bound = fn.bind(null);
            var proxy = new Proxy(fn, {get(t,k){return k === 'prototype' ? null : t[k]}});
            other.ArrayBuffer = function() {};
            other.SharedArrayBuffer = function() {};
            other.DataView = function() {};
            var ctors = [Object, Array, Number, String, Boolean, Date, ArrayBuffer, SharedArrayBuffer, DataView];
            var args = [[{}],[1,2],[3],['hi'],[true],[0],[2],[2],[new ArrayBuffer(2)]];
            var checks=[];
            for(var t of [fn,bound,proxy]){
                for(var i=0;i<ctors.length;i++){
                    checks.push(Object.getPrototypeOf(Reflect.construct(ctors[i],args[i],t))===original[i]);
                }
            }
            checks.every(Boolean)
        "
        ),
        "true"
    );
}

#[test]
fn proxy_exotic_call_and_construct_keep_the_callers_realm_before_the_trap() {
    let (mut dom, mut runtime) = page();
    let other = runtime.create_realm(&mut dom);
    let global = runtime.realm.global_of(other);
    runtime
        .realm
        .set_global("other", crate::JsValue::Object(global));
    run_in(
        &mut dom,
        &mut runtime,
        other,
        r"
        globalThis.p = new Proxy(function(){}, {
            apply(t, receiver, args) { return [args, []]; },
            construct(t, args, n) { return [args, []]; }
        });
        globalThis.rev = Proxy.revocable(function(){}, {});
        rev.revoke();
        globalThis.bad = new Proxy(function(){}, {apply: 1, construct(){return 1;}});
        globalThis.foreignThrow = new Proxy(function(){}, {
            apply(){throw new TypeError('trap');},
            construct(){throw new TypeError('trap');}
        });
        globalThis.bound = p.bind(null);
        globalThis.forward = new Proxy(function(){ return []; }, {});
    ",
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            r"
            var a=other.p(1), b=new other.p(2), c=other.bound(3), d=new other.bound(4);
            var checks=[a[0].constructor===Array, a[1].constructor===other.Array,
                b[0].constructor===Array,b[1].constructor===other.Array,
                c[0].constructor===Array,c[1].constructor===other.Array,
                d[0].constructor===Array,d[1].constructor===other.Array,
                a[0][0]===1,b[0][0]===2,c[0][0]===3,d[0][0]===4,
                other.forward().constructor===other.Array];
            for(var f of [()=>other.rev.proxy(),()=>new other.rev.proxy(),
                           ()=>other.bad(),()=>new other.bad()]) {
                try {f();checks.push(false);}catch(e){checks.push(e.constructor===TypeError);}
            }
            for(var f of [()=>other.foreignThrow(),()=>new other.foreignThrow()]) {
                try {f();checks.push(false);}catch(e){checks.push(e.constructor===other.TypeError);}
            }
            [checks.length, checks.every(Boolean)].join()
        "
        ),
        "19,true"
    );
}

#[test]
fn dynamic_coroutine_constructors_preserve_kind_and_new_target_realm() {
    let (mut dom, mut runtime) = page();
    let other = runtime.create_realm(&mut dom);
    let global = runtime.realm.global_of(other);
    runtime
        .realm
        .set_global("other", crate::JsValue::Object(global));
    run_in(
        &mut dom,
        &mut runtime,
        other,
        r"
        globalThis.protos = [
            Object.getPrototypeOf(function*(){}),
            Object.getPrototypeOf(async function(){}),
            Object.getPrototypeOf(async function*(){})
        ];
        globalThis.target = function(){};
        target.prototype = null;
    ",
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            r"
        var ordinary = [
            Object.getPrototypeOf(function*(){}),
            Object.getPrototypeOf(async function(){}),
            Object.getPrototypeOf(async function*(){})
        ];
        var bodies = ['yield a+1;', 'return a+1;', 'yield a+1;'];
        var checks=[];
        for(var i=0;i<ordinary.length;i++){
            var C = ordinary[i].constructor;
            var f = C('a',bodies[i]);
            var g = new C('a',bodies[i]);
            var h = Reflect.construct(C,['a',bodies[i]],other.target);
            checks.push(Object.getPrototypeOf(C)===Function,
                Object.getPrototypeOf(f)===ordinary[i],
                Object.getPrototypeOf(g)===ordinary[i],
                Object.getPrototypeOf(h)===other.protos[i],
                ordinary[i]!==other.protos[i],
                f.length===1 && f.name==='anonymous');
            try{new f();checks.push(false)}catch(e){checks.push(e instanceof TypeError)}
        }
        checks.push(ordinary[0].constructor('a','yield a+1;')(10).next().value===11);
        checks.push(Object.getPrototypeOf(async()=>{})===ordinary[1]);
        checks.every(Boolean)
    "
        ),
        "true"
    );
}

#[test]
fn array_species_uses_current_realm_intrinsic_instead_of_foreign_intrinsic_getter() {
    let (mut dom, mut runtime) = page();
    let other = runtime.create_realm(&mut dom);
    run_in(
        &mut dom,
        &mut runtime,
        other,
        r"
            const intrinsic=Array;
            globalThis.make=function(){return [1,2,3]};
            globalThis.count=0;
            Object.defineProperty(intrinsic,Symbol.species,{get(){count++;return intrinsic}});
            globalThis.getCount=function(){return count};
            globalThis.Array=function Replacement(){};
        ",
    );
    for name in ["make", "getCount"] {
        let value = runtime
            .with_realm(other, |runtime| runtime.realm().global(name))
            .unwrap();
        runtime.realm.set_global(name, value);
    }
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            r"
                const result=Array.prototype.map.call(make(),x=>x+1);
                const proxy=new Proxy(make().constructor,{});
                const arr=make();arr.constructor=proxy;
                const other=Array.prototype.slice.call(arr);
                [result.join(),Object.getPrototypeOf(result)===Array.prototype,
                 getCount(),Object.getPrototypeOf(other)===Array.prototype].join('|')
            "
        ),
        "2,3,4|true|1|false"
    );
}

#[test]
fn disposal_constructors_use_the_original_new_target_realm_intrinsics() {
    let (mut dom, mut runtime) = page();
    let foreign = runtime.create_realm(&mut dom);
    let global = runtime.realm.global_of(foreign);
    runtime
        .realm
        .set_global("foreign", crate::JsValue::Object(global));
    run_in(
        &mut dom,
        &mut runtime,
        foreign,
        r"
        globalThis.savedPrototypes=[DisposableStack.prototype,AsyncDisposableStack.prototype,SuppressedError.prototype];
        globalThis.target=function(){};
        target.prototype=undefined;
        globalThis.DisposableStack=function Replacement(){};
        globalThis.AsyncDisposableStack=function Replacement(){};
        globalThis.SuppressedError=function Replacement(){};
    ",
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            r"
        [DisposableStack,AsyncDisposableStack,SuppressedError].map((C,i)=>
            Object.getPrototypeOf(Reflect.construct(C,[],foreign.target))===foreign.savedPrototypes[i]
        ).join('|')
    "
        ),
        "true|true|true"
    );
}

#[test]
fn native_error_prototype_fallback_uses_foreign_original_intrinsics_after_rebinding() {
    let (mut dom, mut runtime) = page();
    let foreign = runtime.create_realm(&mut dom);
    let global = runtime.realm.global_of(foreign);
    runtime
        .realm
        .set_global("foreign", crate::JsValue::Object(global));
    run_in(
        &mut dom,
        &mut runtime,
        foreign,
        r"
        globalThis.protos=[Error,EvalError,RangeError,ReferenceError,SyntaxError,TypeError,URIError].map(C=>C.prototype);
        globalThis.target=function(){};
        target.prototype=undefined;
        for(const n of ['Error','EvalError','RangeError','ReferenceError','SyntaxError','TypeError','URIError'])
            globalThis[n]=function Replacement(){};
    ",
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            r"
        [Error,EvalError,RangeError,ReferenceError,SyntaxError,TypeError,URIError].every((C,i)=>
            Object.getPrototypeOf(Reflect.construct(C,[],foreign.target))===foreign.protos[i]
        )
    "
        ),
        "true"
    );
}

#[test]
fn derived_constructor_final_checks_use_the_caller_realm_but_body_errors_do_not() {
    let (mut dom, mut runtime) = page();
    let foreign = runtime.create_realm(&mut dom);
    let global = runtime.realm.global_of(foreign);
    runtime
        .realm
        .set_global("foreign", crate::JsValue::Object(global));
    run_in(
        &mut dom,
        &mut runtime,
        foreign,
        r"
        globalThis.badResult=class extends Object { constructor(){return 0;} };
        globalThis.missingSuper=class extends Object { constructor(){} };
        globalThis.badBody=class extends Object { constructor(){null.x;} };
        globalThis.badThis=class extends Object { constructor(){return this;} };
        globalThis.valid=class extends Object { constructor(){return {ok:1};} };
    ",
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            r"
            let rows=[];
            for(let C of [foreign.badResult,foreign.missingSuper,foreign.badBody,foreign.badThis]){
                try {new C(); rows.push('bad');}
                catch(e){rows.push([e instanceof TypeError,e instanceof ReferenceError,
                    e instanceof foreign.TypeError,e instanceof foreign.ReferenceError].join(','))}
            }
            rows.push(new foreign.valid().ok);
            rows.join('|')
        "
        ),
        "true,false,false,false|false,true,false,false|false,false,true,false|false,false,false,true|1"
    );
}
