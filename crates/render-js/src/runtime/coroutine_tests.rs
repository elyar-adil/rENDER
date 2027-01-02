//! Generators and async functions: suspension, resumption, and the control
//! flow that has to survive both.

use crate::{JsErrorKind, JsRuntime};
use render_html::parse_document;

/// Run `source`, then drain timers and microtasks, and return `log.join(',')`.
fn run(source: &str) -> Result<String, crate::JsError> {
    let mut dom = parse_document("<!doctype html><html><body></body></html>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime.execute(&mut dom, "var log = [];")?;
    runtime.execute(&mut dom, source)?;
    drain(&mut runtime, &mut dom);
    let outcome = runtime.execute(&mut dom, "log.join(',')")?;
    assert!(runtime.prelude_error().is_none());
    Ok(outcome.value.to_js_string().to_lossy())
}

fn drain(runtime: &mut JsRuntime, dom: &mut render_dom::Dom) {
    for _ in 0..200 {
        let microtasks = runtime.take_pending_microtasks();
        let mut progressed = !microtasks.is_empty();
        for microtask in microtasks {
            let _ = runtime.invoke_microtask(dom, microtask);
        }
        let timers = runtime.take_pending_timer_requests();
        progressed |= !timers.is_empty();
        for timer in timers {
            if let crate::TimerRequest::Schedule { id, .. } = timer {
                let _ = runtime.fire_timer(dom, id);
            }
        }
        if !progressed {
            break;
        }
    }
}

fn ok(source: &str) -> String {
    run(source).unwrap_or_else(|error| panic!("{source}\n=> {error}"))
}

#[test]
fn a_generator_suspends_and_resumes_with_sent_values() {
    assert_eq!(
        ok(
            "function* g() { log.push('a'); var x = yield 1; log.push('b' + x); var y = yield 2; return x + y; } \
            var it = g(); var r1 = it.next(); var r2 = it.next(10); var r3 = it.next(5); \
            log.push(r1.value, r1.done, r2.value, r2.done, r3.value, r3.done);"
        ),
        "a,b10,1,false,2,false,15,true"
    );
}

#[test]
fn a_generator_does_not_start_until_next_is_called() {
    assert_eq!(
        ok(
            "function* g() { log.push('started'); yield 1; } var it = g(); log.push('created'); it.next();"
        ),
        "created,started"
    );
}

#[test]
fn generators_are_lazy_iterables() {
    assert_eq!(
        ok("function* count() { var i = 0; while (true) yield i++; } \
            var out = []; for (var n of count()) { if (n > 3) break; out.push(n); } log.push(out.join('')); \
            log.push(Array.from({ [Symbol.iterator]: function* () { yield 'x'; yield 'y'; } }).join(''));"),
        "0123,xy"
    );
}

#[test]
fn spread_destructuring_and_collections_consume_generators() {
    assert_eq!(
        ok("function* g() { yield 1; yield 2; yield 3; } \
            log.push([...g()].join('')); var [a, b] = g(); log.push(a + b); \
            log.push(new Set(g()).size); log.push(Math.max(...g()));"),
        "123,3,3,3"
    );
}

#[test]
fn suspended_array_assignment_captures_target_before_iterator_step() {
    assert_eq!(
        ok(r"
            let target={}, original=target, steps=0, closes=0;
            const values={ [Symbol.iterator](){return this},
                next(){steps++;return {done:false,value:7}},
                return(){closes++;return {}}
            };
            function* g(){for ([target[yield 'key']] of [values]){}}
            let it=g(); log.push(it.next().value,steps,closes);
            target={}; log.push(it.next('p').done,steps,closes,original.p,String(target.p));
        "),
        "key,0,0,true,1,1,7,undefined"
    );
    assert_eq!(
        ok(r"
            let target={}, original=target;
            function* g(){[target.x=yield 'default']=[undefined]}
            let it=g();log.push(it.next().value);target={};
            log.push(it.next(42).done,original.x,String(target.x));
        "),
        "default,true,42,undefined"
    );
}

#[test]
fn suspended_rest_target_closes_pattern_before_outer_iterator_on_return() {
    assert_eq!(
        ok(r"
            let first, target={};
            const inner={ [Symbol.iterator](){return this},
                next(){log.push('inner.next');return {done:false,value:1}},
                return(){log.push('inner.close');return {}}
            };
            const outer={ [Symbol.iterator](){return this},
                next(){log.push('outer.next');return {done:false,value:inner}},
                return(){log.push('outer.close');return {}}
            };
            function* g(){for ([first,...target[yield 'rest']] of outer){log.push('body')}}
            const it=g();log.push(it.next().value,first);
            const marker={id:73}, result=it.return(marker);
            log.push(result.value===marker,result.done,String(target.rest));
        "),
        "outer.next,inner.next,rest,1,inner.close,outer.close,true,true,undefined"
    );
}

#[test]
fn suspended_nested_array_closes_innermost_first_and_preserves_throw_identity() {
    assert_eq!(
        ok(r"
            let target={};
            const inner={ [Symbol.iterator](){return this},
                next(){log.push('inner.next');return {done:false,value:3}},
                return(){log.push('inner.close');throw Error('replacement')}
            };
            const outer={ [Symbol.iterator](){return this},
                next(){log.push('outer.next');return {done:false,value:inner}},
                return(){log.push('outer.close');throw Error('replacement')}
            };
            function* g(){[[target[yield 'key']]]=outer}
            const it=g();log.push(it.next().value);
            const marker={tag:9};
            try{it.throw(marker)}catch(e){log.push(e===marker,e.tag)}
            log.push(it.next().done);
        "),
        "outer.next,key,inner.close,outer.close,true,9,true"
    );
}

#[test]
fn pattern_elision_skips_value_getter_and_rest_drains_after_reference() {
    assert_eq!(
        ok(r"
            let target={}, count=0;
            const inner={ [Symbol.iterator](){return this},
                next(){
                    count++;log.push('next'+count);
                    if(count>3)return {done:true};
                    if(count===1)return {done:false,get value(){log.push('elision getter');throw 0}};
                    return {done:false,value:count};
                },
                return(){log.push('close');return {}}
            };
            function* g(){[,...target[yield 'rest']]=inner}
            const it=g();log.push(it.next().value,count);
            log.push(it.next('x').done,target.x.join('|'));
        "),
        "next1,rest,1,next2,next3,next4,true,2|3"
    );
}

#[test]
fn pattern_iterator_step_error_does_not_close_but_abrupt_return_checks_close_result() {
    assert_eq!(
        ok(r"
            let target={};
            const marker={tag:8};
            const inner={ [Symbol.iterator](){return this},
                next(){log.push('next');throw marker},
                return(){log.push('should not close');return {}}
            };
            function* g(){[target[yield 'key']]=inner}
            const it=g();log.push(it.next().value);
            try{it.next('x')}catch(e){log.push(e===marker)}
        "),
        "key,next,true"
    );
    assert_eq!(
        ok(r"
            let target={};
            const inner={ [Symbol.iterator](){return this},
                next(){log.push('should not step');return {done:false,value:1}},
                return(){log.push('close');return 0}
            };
            function* g(){[target[yield 'key']]=inner}
            const it=g();log.push(it.next().value);
            try{it.return('done')}catch(e){log.push(e.name)}
            log.push(it.next().done);
        "),
        "key,close,TypeError,true"
    );
}

#[test]
fn suspended_pattern_default_keeps_named_evaluation_and_rhs_identity() {
    assert_eq!(
        ok(r"
            let a, target={}, rhs=[undefined,5];
            function* g(){return ([a=function(){},target[yield 'key']]=rhs)}
            const it=g();log.push(it.next().value,a.name);
            const result=it.next('p');log.push(result.done,result.value===rhs,target.p);
        "),
        "key,a,true,true,5"
    );
}

#[test]
fn return_and_throw_drive_a_suspended_generator() {
    assert_eq!(
        ok(
            "function* g() { try { yield 1; yield 2; } finally { log.push('cleanup'); } } \
            var it = g(); it.next(); var r = it.return('bye'); log.push(r.value, r.done, it.next().done);"
        ),
        "cleanup,bye,true,true"
    );
    assert_eq!(
        ok(
            "function* g() { try { yield 1; } catch (e) { log.push('caught ' + e); yield 'recovered'; } } \
            var it = g(); it.next(); log.push(it.throw('boom').value);"
        ),
        "caught boom,recovered"
    );
    assert_eq!(
        ok(
            "function* g() { yield 1; } var it = g(); try { it.throw(new Error('early')); } catch (e) { log.push(e.message, it.next().done); }"
        ),
        "early,true"
    );
}

#[test]
fn yield_star_delegates_values_and_the_return_value() {
    assert_eq!(
        ok(
            "function* inner() { var got = yield 'i1'; log.push('inner got ' + got); return 'inner-done'; } \
            function* outer() { var r = yield* inner(); log.push(r); yield* [10, 20]; } \
            var it = outer(); log.push(it.next().value); log.push(it.next('sent').value); log.push(it.next().value);"
        ),
        "i1,inner got sent,inner-done,10,20"
    );
}

#[test]
fn loops_and_labels_work_across_a_yield() {
    assert_eq!(
        ok(
            "function* g() { outer: for (var i = 0; i < 3; i++) { for (var j = 0; j < 3; j++) { if (j == 1) continue outer; if (i == 2) break outer; yield i * 10 + j; } } yield 'end'; } \
            log.push([...g()].join('|'));"
        ),
        "0|10|end"
    );
    assert_eq!(
        ok(
            "function* g() { var i = 0; do { yield i; i++; } while (i < 3); } log.push([...g()].join(''));"
        ),
        "012"
    );
    assert_eq!(
        ok(
            "function* g() { switch (yield 'ask') { case 1: yield 'one'; break; case 2: yield 'two'; default: yield 'fall'; } } \
            var it = g(); it.next(); log.push(it.next(2).value, it.next().value, it.next().done);"
        ),
        "two,fall,true"
    );
}

#[test]
fn per_iteration_bindings_survive_a_suspension() {
    assert_eq!(
        ok(
            "function* g() { var fs = []; for (let i = 0; i < 3; i++) { yield i; fs.push(function () { return i; }); } return fs; } \
            var it = g(); var r; while (!(r = it.next()).done) {} log.push(r.value.map(function (f) { return f(); }).join(''));"
        ),
        "012"
    );
    assert_eq!(
        ok(
            "function* g() { var fs = []; for (const x of [1, 2, 3]) { yield x; fs.push(function () { return x; }); } return fs; } \
            var it = g(); var r; while (!(r = it.next()).done) {} log.push(r.value.map(function (f) { return f(); }).join(''));"
        ),
        "123"
    );
}

#[test]
fn finally_runs_on_every_way_out() {
    assert_eq!(
        ok(
            "function* g() { for (var i = 0; i < 3; i++) { try { if (i == 1) continue; if (i == 2) break; yield i; } finally { log.push('f' + i); } } yield 'after'; } \
            log.push([...g()].join(''));"
        ),
        "f0,f1,f2,0after"
    );
    assert_eq!(
        ok(
            "function* g() { try { try { yield 1; return 'r'; } finally { log.push('inner'); } } finally { log.push('outer'); } } \
            var it = g(); it.next(); log.push(it.next().value);"
        ),
        "inner,outer,r"
    );
}

#[test]
fn breaking_out_of_for_of_closes_the_generator() {
    assert_eq!(
        ok(
            "function* g() { try { yield 1; yield 2; } finally { log.push('closed'); } } \
            for (var x of g()) { log.push(x); break; }"
        ),
        "1,closed"
    );
}

#[test]
fn a_running_generator_cannot_be_reentered() {
    let error = run("var it; function* g() { it.next(); yield 1; } it = g(); it.next();")
        .expect_err("re-entry throws");
    assert_eq!(error.kind(), JsErrorKind::Type);
}

#[test]
fn generator_methods_in_classes_and_objects() {
    assert_eq!(
        ok(
            "class C { constructor() { this.items = [1, 2]; } *[Symbol.iterator]() { for (var x of this.items) yield x * 2; } } \
            log.push([...new C()].join(''));"
        ),
        "24"
    );
    assert_eq!(
        ok(
            "var o = { *gen() { yield 'a'; yield 'b'; }, async *noop() {} }; log.push([...o.gen()].join(''));"
        ),
        "ab"
    );
}

// ------------------------------------------------------------------- async

#[test]
fn an_async_function_returns_a_promise_and_runs_to_the_first_await_synchronously() {
    assert_eq!(
        ok(
            "async function f() { log.push('f1'); await null; log.push('f2'); return 7; } \
            var p = f(); log.push('sync', p instanceof Promise); p.then(function (v) { log.push('then' + v); });"
        ),
        "f1,sync,true,f2,then7"
    );
}

#[test]
fn await_waits_for_a_timer() {
    assert_eq!(
        ok(
            "(async function () { log.push(1); var v = await new Promise(function (r) { setTimeout(function () { r(5); }, 0); }); log.push(v); })();"
        ),
        "1,5"
    );
}

#[test]
fn await_inside_expressions_keeps_evaluation_order() {
    assert_eq!(
        ok("function v(x) { log.push('eval' + x); return x; } \
            (async function () { var r = v(1) + await v(2) + v(3); log.push(r); })();"),
        "eval1,eval2,eval3,6"
    );
    assert_eq!(
        ok("var o = { n: 1, m(a, b) { return this.n + a + b; } }; \
            (async function () { log.push(o.m(await 2, await 3)); })();"),
        "6"
    );
    assert_eq!(
        ok(
            "(async function () { var a = [await 1, await 2]; var b = { x: await 3 }; log.push(a.join(''), b.x, `t${await 4}`); })();"
        ),
        "12,3,t4"
    );
    assert_eq!(
        ok(
            "(async function () { var x = 10; x += await 5; log.push(x); log.push((await 0) || (await 'fallback')); log.push(true ? await 'yes' : await 'no'); })();"
        ),
        "15,fallback,yes"
    );
}

#[test]
fn rejection_becomes_an_exception_and_catch_recovers() {
    assert_eq!(
        ok(
            "(async function () { try { await Promise.reject(new Error('nope')); log.push('unreachable'); } catch (e) { log.push('caught ' + e.message); } finally { log.push('fin'); } })();"
        ),
        "caught nope,fin"
    );
    assert_eq!(
        ok(
            "async function f() { throw new Error('inside'); } f().catch(function (e) { log.push('rejected ' + e.message); });"
        ),
        "rejected inside"
    );
    assert_eq!(
        ok(
            "async function f() { await null; null.x; } f().then(null, function (e) { log.push(e instanceof TypeError); });"
        ),
        "true"
    );
}

#[test]
fn async_functions_compose_and_chain() {
    assert_eq!(
        ok("async function add(a, b) { await null; return a + b; } \
            async function main() { var x = await add(1, 2); var y = await add(x, 10); return x + y; } \
            main().then(function (v) { log.push(v); });"),
        "16"
    );
    assert_eq!(
        ok(
            "async function f() { return Promise.resolve('inner'); } f().then(function (v) { log.push(v); });"
        ),
        "inner"
    );
    assert_eq!(
        ok(
            "(async function () { var rs = await Promise.all([1, Promise.resolve(2), (async () => 3)()]); log.push(rs.join('')); })();"
        ),
        "123"
    );
}

#[test]
fn await_adopts_thenables() {
    assert_eq!(
        ok(
            "(async function () { var v = await { then: function (resolve) { resolve('thenable'); } }; log.push(v); })();"
        ),
        "thenable"
    );
}

#[test]
fn await_in_loops_and_with_closures() {
    assert_eq!(
        ok(
            "(async function () { var sum = 0; for (var i = 1; i <= 3; i++) { sum += await i; } log.push(sum); \
            for (const x of [10, 20]) { log.push(await x); } \
            var n = 0; while (n < 2) { await null; n++; } log.push('n' + n); })();"
        ),
        "6,10,20,n2"
    );
    assert_eq!(
        ok(
            "(async function () { var fs = []; for (let i = 0; i < 3; i++) { await null; fs.push(function () { return i; }); } log.push(fs.map(function (f) { return f(); }).join('')); })();"
        ),
        "012"
    );
}

#[test]
fn async_arrows_and_methods() {
    assert_eq!(
        ok(
            "var f = async (x) => { await null; return x * 2; }; f(4).then(function (v) { log.push(v); }); \
            var g = async x => x + 1; g(1).then(function (v) { log.push(v); });"
        ),
        "2,8"
    );
    assert_eq!(
        ok(
            "class A { constructor() { this.k = 3; } async m() { await null; return this.k; } static async s() { return 's'; } } \
            new A().m().then(function (v) { log.push(v); }); A.s().then(function (v) { log.push(v); });"
        ),
        "s,3"
    );
    assert_eq!(
        ok(
            "var o = { v: 9, async m() { await null; return this.v; } }; o.m().then(function (v) { log.push(v); });"
        ),
        "9"
    );
}

#[test]
fn interleaving_follows_the_microtask_queue() {
    assert_eq!(
        ok(
            "async function a() { log.push('a1'); await null; log.push('a2'); } \
            async function b() { log.push('b1'); await null; log.push('b2'); } \
            a(); b(); log.push('main');"
        ),
        "a1,b1,main,a2,b2"
    );
}

#[test]
fn identifiers_named_await_and_yield_still_work_outside_coroutines() {
    assert_eq!(
        ok("var await = 3, yield = 4; log.push(await + yield);"),
        "7"
    );
    assert_eq!(
        ok("function f(await) { return await; } log.push(f(2));"),
        "2"
    );
}

#[test]
fn suspended_coroutines_survive_garbage_collection() {
    let mut dom = parse_document("<!doctype html><html><body></body></html>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            "var log = []; \
             function* g() { var held = { tag: 'kept' }; var items = [1, 2, 3]; for (var x of items) { yield { x: x, held: held }; } } \
             var it = g(); it.next(); \
             (async function () { var local = { v: 'async-local' }; var set = new Set([1, 2]); \
                await new Promise(function (r) { setTimeout(r, 0); }); \
                log.push(local.v, set.size); })();",
        )
        .expect("setup");
    // Allocate and drop plenty of garbage while both coroutines are suspended.
    runtime
        .execute(
            &mut dom,
            "for (var i = 0; i < 3000; i++) { var junk = { a: [i], b: 'x' + i }; }",
        )
        .expect("churn");
    assert!(runtime.collect_garbage() > 0);
    runtime.collect_garbage();
    drain(&mut runtime, &mut dom);
    let outcome = runtime
        .execute(
            &mut dom,
            "var r = it.next(); log.push(r.value.x, r.value.held.tag, it.next().value.x); log.join(',')",
        )
        .expect("resume");
    assert_eq!(
        outcome.value.to_js_string().to_lossy(),
        "async-local,2,2,kept,3"
    );
}

#[test]
fn async_generator_yields_values_and_then_completes() {
    assert_eq!(
        ok("async function* g() { yield 1; yield 2; return 3; } \
            var it = g(); \
            it.next().then(function (r) { log.push(r.value, r.done); }); \
            it.next().then(function (r) { log.push(r.value, r.done); }); \
            it.next().then(function (r) { log.push(r.value, r.done); }); \
            it.next().then(function (r) { log.push(r.value, r.done); });"),
        "1,false,2,false,3,true,,true"
    );
}

#[test]
fn async_generator_body_starts_on_the_first_next() {
    assert_eq!(
        ok(
            "async function* g() { log.push('started'); } var it = g(); log.push('created'); it.next();"
        ),
        "created,started"
    );
}

#[test]
fn async_generator_queues_requests_in_order() {
    assert_eq!(
        ok(
            "async function* g() { var a = yield 1; log.push('a' + a); var b = yield 2; log.push('b' + b); } \
            var it = g(); it.next('x'); it.next('p'); it.next('q');"
        ),
        "ap,bq"
    );
}

#[test]
fn async_generator_yield_awaits_its_operand() {
    assert_eq!(
        ok(
            "async function* g() { yield Promise.resolve(7); } g().next().then(function (r) { log.push(r.value, r.done); });"
        ),
        "7,false"
    );
}

#[test]
fn async_generator_return_awaits_its_operand() {
    assert_eq!(
        ok(
            "async function* g() { return Promise.resolve(9); } g().next().then(function (r) { log.push(r.value, r.done); });"
        ),
        "9,true"
    );
}

#[test]
fn async_generator_return_resumes_through_finally() {
    assert_eq!(
        ok(
            "async function* g() { try { yield 1; } finally { log.push('fin'); } } \
            var it = g(); it.next().then(function () { return it.return(5); }) \
              .then(function (r) { log.push(r.value, r.done); });"
        ),
        "fin,5,true"
    );
}

#[test]
fn async_generator_throw_is_delivered_into_the_body_at_yield() {
    assert_eq!(
        ok(
            "async function* g() { try { yield 1; } catch (e) { log.push('caught' + e); yield 2; } } \
            var it = g(); it.next().then(function () { return it.throw('boom'); }) \
              .then(function (r) { log.push(r.value, r.done); });"
        ),
        "caughtboom,2,false"
    );
}

#[test]
fn async_generator_return_before_start_completes_without_running_the_body() {
    assert_eq!(
        ok("async function* g() { log.push('never'); } var it = g(); \
            it.return(4).then(function (r) { log.push(r.value, r.done); });"),
        "4,true"
    );
}

#[test]
fn async_generator_throw_before_start_rejects() {
    assert_eq!(
        ok("async function* g() { log.push('never'); } var it = g(); \
            it.throw('x').catch(function (e) { log.push('rejected' + e); });"),
        "rejectedx"
    );
}

#[test]
fn async_generator_after_completion_answers_done() {
    assert_eq!(
        ok("async function* g() {} var it = g(); \
            it.next().then(function () { return it.next(); }).then(function (r) { log.push(r.value, r.done); });"),
        ",true"
    );
}

#[test]
fn generator_lexical_head_tdz_survives_rhs_suspension_and_iteration() {
    assert_eq!(
        ok(r"
            let x='outer'; var probe;
            function* g() {
                for (let [x] of (probe=()=>typeof x, yield 'rhs')) {
                    yield x;
                }
            }
            var it=g(); log.push(it.next().value);
            try {probe();}catch(e){log.push(e.name);}
            log.push(it.next([[9]]).value);
            try {probe();}catch(e){log.push(e.name);}
            log.push(it.next().done,x);
        "),
        "rhs,ReferenceError,9,ReferenceError,true,outer"
    );
}

#[test]
fn async_for_await_lexical_head_tdz_is_distinct_from_body_bindings() {
    assert_eq!(
        ok(r"
           let x='outer'; var probe;
           (async function(){
             for await (const [x] of (probe=()=>typeof x, await Promise.resolve([[7]]))) {
                 log.push(x);
             }
             try {probe();}catch(e){log.push(e.name);}
             log.push(x);
           })();
        "),
        "7,ReferenceError,outer"
    );
    assert_eq!(
        ok(r"
            let x=1;
            (async function(){
              try { for await (let x of [x]) {} }
              catch(e){ log.push(e.name); }
            })();
        "),
        "ReferenceError"
    );
}

#[test]
fn for_await_reads_an_async_generator() {
    assert_eq!(
        ok("async function* g() { yield 1; yield 2; } \
            (async function () { for await (var x of g()) { log.push(x); } })();"),
        "1,2"
    );
}

#[test]
fn for_await_over_a_sync_iterable_awaits_each_value() {
    assert_eq!(
        ok(
            "(async function () { for await (var x of [Promise.resolve('a'), 'b']) { log.push(x); } })();"
        ),
        "a,b"
    );
}

#[test]
fn breaking_out_of_for_await_awaits_return() {
    assert_eq!(
        ok(
            "var iterable = { [Symbol.asyncIterator]() { var i = 0; return { \
                next() { return Promise.resolve({ value: i++, done: false }); }, \
                return() { log.push('return'); return Promise.resolve({ done: true }); } }; } }; \
            (async function () { for await (var x of iterable) { log.push(x); if (x === 1) { break; } } log.push('after'); })();"
        ),
        "0,1,return,after"
    );
}

#[test]
fn generator_parameter_patterns_bind_at_the_call() {
    // A later default initializer runs during the call, so it sees the
    // pattern's binding before the generator body (which has not run) does.
    assert_eq!(
        ok(
            "var captured = 'unbound'; function* g([a], b = (captured = a)) { yield; } g([9]); log.push(String(captured));"
        ),
        "9"
    );
    assert_eq!(
        ok(
            "var ran = 0; function* g({}) { ran++; } try { g(null); } catch (e) { log.push(e.constructor.name); } log.push(ran);"
        ),
        "TypeError,0"
    );
}

#[test]
fn async_generator_parameter_patterns_throw_at_the_call() {
    assert_eq!(
        ok(
            "async function* g({}) { log.push('body'); } try { g(null); } catch (e) { log.push('sync ' + e.constructor.name); }"
        ),
        "sync TypeError"
    );
}

#[test]
fn async_generator_yield_star_drives_an_async_iterator() {
    assert_eq!(
        ok(
            "var inner = { [Symbol.asyncIterator]() { var i = 0; return { \
                next(v) { log.push('n' + v); i++; return Promise.resolve({ value: i * 10, done: i > 2 }); } }; } }; \
            async function* g() { var r = yield* inner; return 'end' + r; } \
            var it = g(); var out = []; \
            it.next('a').then(function (x) { out.push(x.value, x.done); return it.next('b'); }) \
              .then(function (x) { out.push(x.value, x.done); return it.next('c'); }) \
              .then(function (x) { out.push(x.value, x.done); log.push(out.join('|')); });"
        ),
        "nundefined,nb,nc,10|false|20|false|end30|true"
    );
}

#[test]
fn async_generator_yield_star_return_is_awaited_and_delegated() {
    assert_eq!(
        ok("var inner = { [Symbol.asyncIterator]() { return { \
                next() { return Promise.resolve({ value: 'x', done: false }); }, \
                return(v) { log.push('ret' + v); return Promise.resolve({ value: 'R' + v, done: true }); } }; } }; \
            async function* g() { try { yield* inner; } finally { log.push('fin'); } } \
            var it = g(); \
            it.next().then(function () { return it.return('z'); }) \
              .then(function (r) { log.push(r.value + '|' + r.done); });"),
        "retz,fin,Rz|true"
    );
}

#[test]
fn async_generator_yield_star_throw_reaches_the_inner_throw() {
    assert_eq!(
        ok("var inner = { [Symbol.asyncIterator]() { return { \
                next() { return Promise.resolve({ value: 1, done: false }); }, \
                throw(e) { log.push('thr' + e); return Promise.resolve({ value: 'caught', done: true }); } }; } }; \
            async function* g() { var r = yield* inner; log.push('after' + r); } \
            var it = g(); \
            it.next().then(function () { return it.throw('boom'); }) \
              .then(function (r) { log.push(r.value + '|' + r.done); });"),
        "thrboom,aftercaught,undefined|true"
    );
}

#[test]
fn async_generator_yield_star_without_throw_closes_and_throws_a_type_error() {
    assert_eq!(
        ok("var inner = { [Symbol.asyncIterator]() { return { \
                next() { return Promise.resolve({ value: 1, done: false }); }, \
                return() { log.push('closed'); return Promise.resolve({ done: true }); } }; } }; \
            async function* g() { yield* inner; } \
            var it = g(); \
            it.next().then(function () { return it.throw(new Error('x')); }) \
              .then(null, function (e) { log.push(e.constructor.name); });"),
        "closed,TypeError"
    );
}

#[test]
fn async_generator_yield_star_over_a_sync_iterable_awaits_its_values() {
    assert_eq!(
        ok("async function* g() { yield* [Promise.resolve(1), 2]; } \
            var it = g(); \
            it.next().then(function (r) { log.push(r.value); return it.next(); }) \
              .then(function (r) { log.push(r.value, r.done); });"),
        "1,2,false"
    );
}

#[test]
fn generator_objects_inherit_from_their_function_prototype() {
    assert_eq!(
        ok(
            "function* g() {} log.push(Object.getPrototypeOf(g()) === g.prototype, g.prototype.hasOwnProperty('constructor'));"
        ),
        "true,false"
    );
    assert_eq!(
        ok(
            "async function* g() {} var P = Object.getPrototypeOf(Object.getPrototypeOf(g())); log.push(P.hasOwnProperty(Symbol.toStringTag), P.next.length, P.return.length, P.throw.length);"
        ),
        "true,1,1,1"
    );
}

#[test]
fn promise_resolve_wraps_a_promise_whose_constructor_is_not_promise() {
    assert_eq!(
        ok("var p = Promise.resolve(1); \
            Object.defineProperty(p, 'constructor', { get() { throw new Error('ctor'); } }); \
            (async function () { try { await p; log.push('ok'); } catch (e) { log.push('caught ' + e.message); } })();"),
        "caught ctor"
    );
}

#[test]
fn suspended_object_assignment_keeps_key_target_get_and_default_order() {
    assert_eq!(
        ok(r"
            let target={}, original=target;
            const source={get p(){log.push('get');return undefined}};
            function* g(){({[yield 'property']:target[yield 'key']=yield 'default'}=source)}
            let it=g();log.push(it.next().value);
            log.push(it.next('p').value);target={};
            log.push(it.next('answer').value);
            log.push(it.next(42).done,original.answer,String(target.answer));
        "),
        "property,key,get,default,true,42,undefined"
    );
}

#[test]
fn suspended_object_rest_resolves_target_before_copying_properties() {
    assert_eq!(
        ok(r"
            let target={}, original=target;
            let source={get p(){log.push('get');return 7}};
            function* g(){({...target[yield 'rest']}=source)}
            let a=g();log.push(a.next().value,a.return('stop').value);
            let b=g();log.push(b.next().value);target={};
            log.push(b.next('r').done,original.r.p,String(target.r));
        "),
        "rest,stop,rest,get,true,7,undefined"
    );
}

#[test]
fn nested_suspended_object_pattern_closes_the_real_outer_array_iterator() {
    assert_eq!(
        ok(r"
            let target={};
            const source={ [Symbol.iterator](){return this},
                next(){log.push('step');return {done:false,value:{p:2}}},
                return(){log.push('close');return {}}
            };
            function* g(){[{p:target[yield 'key']}]=source}
            let it=g();log.push(it.next().value);log.push(it.return('stop').value);
        "),
        "step,key,close,stop"
    );
}

#[test]
fn object_pattern_converts_computed_key_once_and_excludes_it_from_rest() {
    assert_eq!(
        ok(r"
            let x, rest;
            const sym=Symbol(), key={toString(){log.push('coerce');return 'a'}};
            const source={a:1,b:2,[sym]:3,c:4};
            function* g(){({[yield 'property']:x,[sym]:x,...rest}=source)}
            let it=g();log.push(it.next().value);log.push(it.next(key).done,x,
              String(rest.a),rest.b,String(rest[sym]),rest.c);
        "),
        "property,coerce,true,3,undefined,2,undefined,4"
    );
}

#[test]
fn async_object_assignment_uses_named_default_and_original_source_result() {
    assert_eq!(
        ok(r"
            let x,source={};
            async function f(){
                let result=({[await Promise.resolve('a')]:x=function(){}}=source);
                log.push(x.name,result===source);
            }
            f();
        "),
        "x,true"
    );
}

#[test]
fn pattern_records_a_noncallable_next_until_an_actual_step() {
    assert_eq!(
        ok(r"
            var iterator={get next(){log.push('get-next');return undefined},
                return(){log.push('close');return {}}};
            var iterable={[Symbol.iterator](){return iterator}}, target={};
            function* g(){[target[yield 'key']]=iterable}
            var it=g();
            log.push(it.next().value);
            var exit=it.return(9);log.push(exit.value,exit.done);
            it=g();log.push(it.next().value);
            try{it.next('x')}catch(e){log.push(e.name)}
        "),
        "get-next,key,close,9,true,get-next,key,TypeError"
    );
}

#[test]
fn for_of_suspended_rest_reference_closes_without_calling_missing_next() {
    assert_eq!(
        ok(r"
            var marker={tag:7};
            var iterator={return(){log.push('close');throw marker}};
            var iterable={[Symbol.iterator](){return iterator}};
            function* g(){for ([...{}[yield 'key']] of [iterable]){}}
            var it=g();log.push(it.next().value);
            try{it.return()}catch(e){log.push(e===marker,e.tag)}
        "),
        "key,close,true,7"
    );
}

#[test]
fn empty_sync_patterns_close_without_invoking_next_and_elisions_skip_value_getter() {
    assert_eq!(
        ok(r"
            var bad={get next(){log.push('next');return null},
                return(){log.push('close');return {}}};
            var iterable={[Symbol.iterator](){return bad}};
            []=iterable;var []=iterable;
            var good={next(){log.push('step');return {get done(){log.push('done');return false},
                       get value(){throw Error('elision must not read value')}}},
                       return(){log.push('end');return {}}};
            var values={[Symbol.iterator](){return good}};
            [,]=values;var [,]=values;
        "),
        "next,close,next,close,step,done,end,step,done,end"
    );
}

#[test]
fn sync_object_pattern_resolves_default_and_rest_target_before_getting_values() {
    assert_eq!(
        ok(r"
            var target={};
            var key=()=>{log.push('key');return 'answer'};
            var src={get p(){log.push('get');return undefined}};
            ({p:target[key()]=(log.push('default'),42)}=src);
            log.push(target.answer);
            ({...target[key()]}=src);
            log.push(Object.hasOwn(target.answer,'p'));
        "),
        "key,get,default,42,key,get,true"
    );
}

#[test]
fn object_destructuring_getv_uses_primitive_receiver() {
    assert_eq!(
        ok(r"
            Object.defineProperty(Number.prototype,'probe',{get:function(){'use strict';return typeof this}});
            var a;({probe:a}=1);var {probe:b}=2;log.push(a,b);
        "),
        "number,number"
    );
}

#[test]
fn for_in_assignment_head_resumes_rhs_and_each_reference_in_source_order() {
    assert_eq!(
        ok(r"
            const target={}; let calls=0;
            function* g(){
                outer: for(target[yield 'key'] in yield 'rhs'){
                    log.push(target.p,target.q);
                    if(++calls===1) continue outer;
                    break outer;
                }
            }
            const it=g();log.push(it.next().value,it.next({a:1,b:2,c:3}).value);
            log.push(it.next('p').value,it.next('q').done,calls,target.p,target.q);
        "),
        "rhs,key,a,,a,b,key,true,2,a,b"
    );
    assert_eq!(
        ok(r"
            let k='untouched';
            async function f(){
                for(k in await 'ab') log.push(k);
                for(k in await null) log.push('wrong');
                log.push(k);
            }
            f();log.push('sync');
        "),
        "sync,0,1,1"
    );
}

#[test]
fn for_in_primitive_wrappers_enumerate_inherited_keys_and_ignore_nullish() {
    assert_eq!(
        ok(r"
            String.prototype.extra=1; Number.prototype.more=2;
            let key='untouched';
            for(key in 'ab')log.push(key);
            for(const x in 7)log.push(x);
            for(key in null)log.push('wrong');
            for(key in undefined)log.push('wrong');
            log.push(key);delete String.prototype.extra;delete Number.prototype.more;
        "),
        "0,1,extra,more,extra"
    );
}

#[test]
fn suspended_for_in_reads_every_snapshot_key_once_in_order() {
    assert_eq!(
        ok(r"
            let obj=Object.create(null);
            for(let i=0;i<512;i++)obj['key'+i]=i;
            async function f(){
                let count=0,sum=0,last='';
                for(const key in await obj){count++;sum+=obj[key];last=key;}
                log.push(count,sum,last);
            }
            f();log.push('sync');
        "),
        "sync,512,130816,key511"
    );
}

#[test]
fn for_in_omits_deleted_own_keys_and_non_enumerable_shadows() {
    assert_eq!(
        ok(r"
            let prototype={shadow:1,tail:2};
            let obj=Object.create(prototype);
            obj.a=1;obj.b=2;obj.c=3;
            Object.defineProperty(obj,'shadow',{value:0,enumerable:false});
            obj[Symbol('skip')]=4;
            for(let k in obj){log.push(k);if(k==='a') delete obj.b;}
            let target={};let other={a:1,b:2,c:3};
            for(target.key in other){log.push(target.key);if(target.key==='a')delete other.b;}
        "),
        "a,c,tail,a,c"
    );
}

#[test]
fn for_in_cursor_observes_mutation_across_yields_and_gc() {
    let mut dom = parse_document("<!doctype html><p></p>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            r"
        var obj={a:1,b:2,c:3};
        function* walk(){for(let k in obj)yield k;}
        function* temporary(){for(let k in {x:1,y:2,z:3})yield k;}
        var a=walk(), b=temporary();
        var log=[a.next().value,b.next().value];
        delete obj.b;
    ",
        )
        .expect("start and suspend");
    runtime.collect_garbage();
    runtime.collect_garbage();
    let outcome = runtime
        .execute(
            &mut dom,
            r"
        log.push(a.next().value,a.next().done,b.next().value,b.next().value,b.next().done);
        log.join(',');
    ",
        )
        .expect("resume live iterator after collection");
    assert_eq!(
        outcome.value.to_js_string().to_lossy(),
        "a,x,c,true,y,z,true"
    );
}

#[test]
fn for_in_invokes_proxy_own_keys_and_descriptors_instead_of_inspecting_storage() {
    assert_eq!(
        ok(r"
            let target=Object.create(null);target.a=1;target.b=2;target.c=3;
            let keys=0,descriptors=[];
            let proxy=new Proxy(target,{
                ownKeys(t){keys++;return ['a','b','c'];},
                getOwnPropertyDescriptor(t,k){descriptors.push(k);return k==='b'?undefined:Reflect.getOwnPropertyDescriptor(t,k);}
            });
            for(let k in proxy)log.push(k);
            log.push(keys,descriptors.join('-'));
            let revoked=Proxy.revocable({},{});revoked.revoke();
            try{for(let k in revoked.proxy)log.push('wrong');}catch(e){log.push(e.name);}
        "),
        "a,c,1,a-b-c,TypeError"
    );
}

#[test]
fn for_in_preserves_utf16_property_key_identity() {
    assert_eq!(
        ok(r"
            const obj={};obj['\uD800']=1;obj['\uE000']=2;
            let key;
            for(key in obj)log.push(key.charCodeAt(0),obj[key]);
            async function f(){for(let k in await obj)log.push(k.charCodeAt(0),obj[k]);}
            f();
        "),
        "55296,1,57344,2,55296,1,57344,2"
    );
}

#[test]
fn declaration_patterns_suspend_without_turning_initialization_into_assignment() {
    assert_eq!(
        ok(r"
            async function f(){
                var {[await Promise.resolve('a')]:x=await 7,...rest}={a:undefined,b:9};
                const [first=await 3,second=first]=[undefined,undefined];
                let [third=await 4]=[];
                log.push(x,rest.b,first,second,third);
                try{let {a=await b,b=1}={};log.push('wrong')}catch(e){log.push(e.name)};
            }
            f();log.push('sync');
        "),
        "sync,7,9,3,3,4,ReferenceError"
    );
}

#[test]
fn suspended_binding_pattern_holds_iterator_and_closes_on_abrupt_resume() {
    assert_eq!(
        ok(r"
            let iterator={ [Symbol.iterator](){return this},next(){log.push('next');return {done:false,value:undefined}},return(){log.push('close');return {}}};
            function* g(){let [x=yield 'default',y=3]=iterator;log.push(x,y);}
            let it=g();log.push(it.next().value);log.push(it.next(7).done);
            let abrupt=g();log.push(abrupt.next().value);
            try{abrupt.throw('stop')}catch(e){log.push(e)};
        "),
        "next,default,next,close,7,3,true,next,default,close,stop"
    );
}

#[test]
fn suspending_class_heritage_preserves_inner_tdz_and_naming() {
    assert_eq!(
        ok(r"
class Base { value(){return 3} }
let saved;
async function f(){
    class C extends (saved=()=>C, await Promise.resolve(Base)){
        static [(()=>{try{C;log.push('wrong')}catch(e){log.push(e.name)}return 'ok'})()]=7;
        value(){return super.value()+1}
    }
    let original=C;
    C=5;
    log.push(saved()===original, original.ok,new original().value(),C);
    let Named=class extends (await Base) {};
    let Assigned;
    Assigned=class extends (await Base) {};
    let obj={Prop:class extends (await Base) {}};
    log.push(Named.name,Assigned.name,obj.Prop.name);
    try{class Bad extends (await Bad) {} log.push('wrong')}catch(e){log.push(e.name)}
    log.push('done');
}
f();log.push('sync');


"),
        "sync,ReferenceError,true,7,4,5,Named,Assigned,Prop,ReferenceError,done"
    );
}

#[test]
fn suspending_class_heritage_closes_scope_on_invalid_or_abrupt_resume() {
    assert_eq!(
        ok(r"
class Parent{}
let capture;
function* g(){
    try {
        class K extends (capture=()=>K,yield 'heritage'){ static own=9 }
        log.push(new K() instanceof Parent,K.own,capture()===K);
        yield K.name;
    }catch(e){log.push(e.name)}
    finally{log.push('finally')}
}
let a=g();log.push(a.next().value);try{capture()}catch(e){log.push(e.name)}
log.push(a.next(Parent).value,a.next().done);
let b=g();log.push(b.next().value,b.next(4).done);try{capture()}catch(e){log.push(e.name)}
let c=g();log.push(c.next().value,c.return('cancel').value);try{capture()}catch(e){log.push(e.name)}


"),
        "heritage,ReferenceError,true,9,true,finally,K,true,TypeError,finally,heritage,true,ReferenceError,finally,heritage,cancel,ReferenceError"
    );
}

#[test]
fn suspending_class_keys_preserve_heritage_key_conversion_and_initialization_order() {
    assert_eq!(
        ok(r"
            class Base {}
            let Parent = new Proxy(Base,{get(t,k,r){if(k==='prototype') log.push('prototype');return Reflect.get(t,k,r)}});
            let capture;
            function* g(){
                class C extends Parent {
                    [(capture=()=>C, yield 'first')](x){return x+1}
                    static [(log.push('middle'), 'middle')] = (log.push('init middle'),3);
                    [yield 'last'] = 7;
                    static { log.push('static block'); }
                }
                log.push(C.middle,new C().abc(4),new C().field,capture()===C);
            }
            let it=g(); log.push(it.next().value);
            try {capture()} catch(e){log.push(e.name)}
            let key={toString(){log.push('convert');return 'abc'}};
            log.push(it.next(key).value);
            log.push(it.next('field').done);
        "),
        "prototype,first,ReferenceError,convert,middle,last,init middle,static block,3,5,7,true,true"
    );
}

#[test]
fn class_key_suspension_cleans_private_frame_after_abrupt_resume() {
    assert_eq!(
        ok(r"
            let inspect;
            function* g(){
              try {
                  class Inner {
                    #p = 8;
                    [(inspect = ()=>Inner, yield 'key')]=1;
                  }
                  log.push(new Inner().good);
              }catch(e){log.push(e)}
              finally{log.push('finally')}
              let later=class Later { [yield 'other'](){return 9} };
              return new later().m();
            }
            let a=g();log.push(a.next().value);
            log.push(a.throw('stop').value);
            log.push(a.next('m').value);
            try{inspect()}catch(e){log.push(e.name)}
            let b=g();log.push(b.next().value,b.return('cancel').value);
        "),
        "key,stop,finally,other,9,ReferenceError,finally,key,cancel"
    );
}

#[test]
fn async_class_keys_await_in_order_and_keep_symbol_members() {
    assert_eq!(
        ok(r"
            let sym=Symbol('key');
            async function f(){
                let C=class {
                    [await Promise.resolve(sym)](){return 5}
                    static [await Promise.resolve('field')]=8;
                };
                log.push(C.name,new C()[sym](),C.field);
            }
            f();log.push('sync');
        "),
        "sync,C,5,8"
    );
}

#[test]
fn resumable_nullish_coalescing_uses_the_actual_nullish_types() {
    assert_eq!(
        ok(r"
            async function f() {
               let a=document.all;
               let never=()=>{log.push('unexpected');return Promise.resolve(6)};
               log.push((a ?? await never())===a);
               log.push(null ?? await Promise.resolve(3));
               log.push(undefined ?? await Promise.resolve(5));
               log.push(0 ?? await never());
            }
            f();log.push('sync');
        "),
        "true,sync,3,5,0"
    );
}

#[test]
fn synchronous_yield_delegation_preserves_iterator_result_identity_and_access_order() {
    assert_eq!(
        ok(r"
            let count=0;
            const intermediate={get done(){log.push('done');return undefined},
                get value(){log.push('value');return 17}};
            const completed={get done(){log.push('completed');return true},
                get value(){log.push('end');return 23}};
            const inner={ [Symbol.iterator](){return this},
                next(){return count++===0?intermediate:completed}};
            function* outer(){return yield* inner}
            const obj=outer();
            const first=obj.next();
            log.push(first===intermediate);
            log.push(first.value);
            const last=obj.next();
            log.push(last.done,last.value);
        "),
        "done,true,value,17,completed,end,true,23"
    );
    assert_eq!(
        ok(r"
            const intermediate={get done(){log.push('done');return false},
                get value(){log.push('value');return 17}};
            const inner={ [Symbol.iterator](){return this},
                next(){return {value:0,done:false}},
                'return'(){return intermediate}};
            function* outer(){yield* inner}
            const obj=outer(); obj.next();
            const first=obj.return('stop');log.push(first===intermediate);
            log.push(first.value);
        "),
        "done,true,value,17"
    );
}

#[test]
fn synchronous_yield_delegation_propagates_abrupt_close_and_method_lookup() {
    assert_eq!(
        ok(r"
            const marker={};
            const inner={ [Symbol.iterator](){return this},
                next(){return {value:0,done:false}},
                get 'return'(){throw marker}};
            function* outer(){yield* inner}
            const obj=outer();obj.next();
            try{obj.throw(1)}catch(e){log.push(e===marker)}
            inner.throw=7;
            const obj2=outer();obj2.next();
            try{obj2.throw(1)}catch(e){log.push(e.name)}
        "),
        "true,TypeError"
    );
}

#[test]
fn optional_chains_suspend_only_after_reaching_a_nonnull_guard() {
    assert_eq!(
        ok(r"
            async function run(){
                const obj={a:[11,22]};
                log.push(obj?.a[await Promise.resolve(1)]);
                log.push(undefined?.a[await Promise.reject('not reached')]);
                let calls=0;
                const absent=null;
                log.push(absent?.[await (++calls)]);
                log.push(calls);
                let target={value:7};
                log.push(delete target?.[await 'value'],target.value);
                log.push(delete absent?.[await (++calls)],calls);
            }
            run();
        "),
        "22,,,0,true,,true,0"
    );
}

#[test]
fn suspended_chain_calls_preserve_reference_and_argument_evaluation_order() {
    assert_eq!(
        ok(r"
            const receiver={mark:'owner',get fn(){
                log.push('getter');
                return function(...args){log.push(this.mark,args.join('/'));return 8}
            }};
            const spread={ [Symbol.iterator](){log.push('iterator');return [1,2][Symbol.iterator]()}};
            async function run(){
                let result=receiver?.fn(...spread,await (log.push('await'),3));
                log.push(result);
                result=(receiver?.[await 'fn'])(4);
                log.push(result);
                let absent=null;
                try{(absent?.[await 'x'])(await (log.push('outer arg'),1))}
                catch(e){log.push(e.name)}
                log.push(absent?.fn(await (log.push('not reached'),1)));
            }
            run();
        "),
        "getter,iterator,await,owner,1/2/3,8,getter,owner,4,8,outer arg,TypeError,"
    );
}
