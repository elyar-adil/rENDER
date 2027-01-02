//! Core-language behaviour that real bundles depend on. Each case is a
//! complete script evaluated in a fresh realm.

use crate::{JsErrorKind, JsRuntime};
use render_html::parse_document;

fn eval(source: &str) -> Result<String, crate::JsError> {
    let mut dom = parse_document("<!doctype html><html><body></body></html>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(&mut dom, source)
        .map(|outcome| outcome.value.to_js_string().to_lossy())
}

fn ok(source: &str) -> String {
    eval(source).unwrap_or_else(|error| panic!("{source}\n=> {error}"))
}

#[test]
fn iterator_prototype_chain_and_native_next_are_brand_specific() {
    assert_eq!(
        ok(r"
            var a = [11].values(), s = 'XY'[Symbol.iterator]();
            var m = new Map([[1,2]]).keys(), t = new Set([3]).values();
            var u = new URLSearchParams('a=1').entries();
            var ap=Object.getPrototypeOf(a), sp=Object.getPrototypeOf(s);
            var mp=Object.getPrototypeOf(m), tp=Object.getPrototypeOf(t), up=Object.getPrototypeOf(u);
            var root=Iterator.prototype;
            var out=[typeof root.next, Object.getPrototypeOf(ap)===root,
                Object.getPrototypeOf(sp)===root,Object.getPrototypeOf(mp)===root,
                Object.getPrototypeOf(tp)===root,Object.getPrototypeOf(up)===root,
                ap!==sp,mp!==tp,mp!==up,
                Object.prototype.toString.call(a),Object.prototype.toString.call(s),
                Object.prototype.toString.call(m),Object.prototype.toString.call(t),
                Object.prototype.toString.call(u)];
            for (var pair of [[ap,'XY'[Symbol.iterator]()], [sp,new Map([[1,2]]).keys()], [mp,new Set([3]).values()], [tp,new URLSearchParams('a=1').entries()], [up,[11].values()]]) {
              try { pair[0].next.call(pair[1]); out.push('bad'); }
              catch(e) { out.push(e.name); }
            }
            out.push(a.next().value,s.next().value,m.next().value,t.next().value,u.next().value.join('='));
            var ordinary = Object.create(root);
            out.push(typeof ordinary.next);
            Object.setPrototypeOf(a,null);
            out.push(typeof a.next);
            out.join('|')
        "),
        "undefined|true|true|true|true|true|true|true|true|[object Array Iterator]|[object String Iterator]|[object Map Iterator]|[object Set Iterator]|[object URLSearchParams Iterator]|TypeError|TypeError|TypeError|TypeError|TypeError|11|X|1|3|a=1|undefined|undefined"
    );
}

#[test]
fn live_map_and_set_iterators_follow_mutations_without_reopening_after_done() {
    assert_eq!(
        ok(r"
            var m=new Map([[1,'a'],[2,'b'],[3,'c']]), it=m.entries();
            var other=m.keys(), out=[it.next().value.join(':'),other.next().value];
            m.delete(1);m.delete(3);m.set(2,'B');m.set(3,'C');m.set(4,'D');
            out.push(it.next().value.join(':'),it.next().value.join(':'),other.next().value);
            m.clear();m.set(5,'E');out.push(it.next().value.join(':'),other.next().value);
            out.push(it.next().done,other.next().done);m.set(6,'F');
            out.push(it.next().done,other.next().done,Array.from(m.values()).join('/'));
            var set=new Set([11,12,13]), values=set.values(), entries=set.entries();
            out.push(values.next().value,entries.next().value.join(':'));
            set.delete(12);set.add(12);set.delete(11);set.add(14);
            for (var value of values) {
                out.push(value);
                if(value===13){set.delete(12);set.add(15)}
            }
            out.push(Array.from(entries).map(x=>x.join(':')).join('/'));
            set.add(16);out.push(values.next().done);
            out.join('|')
        "),
        "1:a|1|2:B|3:C|2|5:E|5|true|true|true|true|E/F|11|11:11|13|14|15|13:13/14:14/15:15|true"
    );
}

#[test]
fn map_set_foreach_observes_live_values_and_reentrant_clear() {
    assert_eq!(
        ok(r"
            var m=new Map([[1,'a'],[2,'b'],[3,'c']]), out=[];
            m.forEach(function(v,k,target){
              out.push(k+':'+v+':'+(target===m)+':'+this.marker);
              if(k===1){m.delete(2);m.set(3,'C');m.set(4,'D')}
              if(k===3){m.delete(1);m.set(1,'A2');}
              if(k===4){m.clear();m.set(5,'E')}
            },{marker:'x'});
            var set=new Set([1,2]);set.forEach(function(v,k,target){
              out.push(v+':'+k+':'+(target===set));
              if(v===1){set.delete(2);set.add(3)}
            });out.join('|')
        "),
        "1:a:true:x|3:C:true:x|4:D:true:x|5:E:true:x|1:1:true|3:3:true"
    );
}

#[test]
fn iterator_intrinsic_accessors_preserve_raw_receivers_and_own_writes() {
    assert_eq!(
        ok(r"
            var intrinsic=Iterator, root=intrinsic.prototype;
            var c=Object.getOwnPropertyDescriptor(root,'constructor');
            var t=Object.getOwnPropertyDescriptor(root,Symbol.toStringTag);
            var iter=root[Symbol.iterator], marker=Symbol();
            var results=[c.get.call(undefined)===intrinsic,t.get.call(null),
                iter.call(marker)===marker,iter.call(null)===null,iter.call(undefined)===undefined,
                c.enumerable,c.configurable,t.enumerable,t.configurable];
            for (var receiver of [undefined,null,true,root]) {
                try {c.set.call(receiver,1);results.push('bad')} catch(e){results.push(e.name)}
            }
            var child=Object.create(root);Object.freeze(root);
            child.constructor=7;child[Symbol.toStringTag]='custom';
            results.push(child.constructor,child[Symbol.toStringTag]);
            c.set.call(child,8);t.set.call(child,'changed');
            results.push(child.constructor,child[Symbol.toStringTag]);
            globalThis.Iterator=42;
            results.push(c.get.call(null)===intrinsic,root.constructor===intrinsic);
            results.join('|')
        "),
        "true|Iterator|true|true|true|false|true|false|true|TypeError|TypeError|TypeError|TypeError|7|custom|8|changed|true|true"
    );
}

#[test]
fn ordinary_and_array_member_reads_preserve_inherited_accessors_and_mutation() {
    assert_eq!(
        ok(r#"
            var calls = 0;
            var prototypeRecord = { value: 3, get extra() { calls++; return this.value + 1; } };
            var child = Object.create(prototypeRecord);
            child.value = 7;
            var array = [2];
            Object.setPrototypeOf(array, prototypeRecord);
            array.value = 12;
            Object.defineProperty(Object.prototype, "shared", {
                value: 43, configurable: true
            });
            var out = [child.value, child.extra, array.extra, child.shared, array.shared,
                       child.absent === undefined, array.absent === undefined, calls];
            delete Object.prototype.shared;
            prototypeRecord.value = 30;
            delete child.value;
            out.push(child.extra, child.shared === undefined, calls);
            out.join()
        "#),
        "7,8,13,43,43,true,true,2,31,true,3"
    );
}

#[test]
fn typed_array_prototype_is_shared_through_the_intrinsic() {
    // §23.2.1: %TypedArray% is the abstract constructor the concrete ones inherit
    // from, and its prototype holds the methods every concrete prototype shares.
    assert_eq!(
        ok(
            "var TA = Object.getPrototypeOf(Int8Array); [TA.name, TA.length, typeof TA.prototype.map, Object.getPrototypeOf(Int8Array.prototype) === TA.prototype, Object.getPrototypeOf(Uint8Array) === TA, new Int8Array(2).hasOwnProperty('length')].join()"
        ),
        "TypedArray,0,function,true,true,false"
    );
    assert_eq!(
        ok("var r; try { Object.getPrototypeOf(Int8Array)(); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(
        ok("Object.prototype.toString.call(new Float64Array(1))"),
        "[object Float64Array]"
    );
}

#[test]
fn typed_array_methods_read_the_view_and_follow_the_spec() {
    assert_eq!(
        ok(
            "var a = new Int8Array([3, 1, 2]); [a.at(-1), a.at(5) === undefined, a.every(function (x) { return x > 0; }), a.some(function (x) { return x > 2; }), a.find(function (x) { return x < 3; }), a.findIndex(function (x) { return x === 2; }), a.findLast(function (x) { return x < 3; }), a.reduce(function (s, x) { return s + x; }), a.reduceRight(function (s, x) { return s + '' + x; }, '')].join()"
        ),
        "2,true,true,true,1,2,2,6,213"
    );
    // Numeric sort puts `NaN` last and `-0` before `+0`.
    assert_eq!(
        ok(
            "var a = new Float64Array([3, NaN, -0, 0, -1]); a.sort(); var out = []; for (var i = 0; i < a.length; i++) out.push(Object.is(a[i], -0) ? '-0' : String(a[i])); out.join('|')"
        ),
        "-1|-0|0|3|NaN"
    );
    assert_eq!(
        ok(
            "var a = new Int8Array([1, 2, 3, 4, 5]); a.copyWithin(0, 3); var out = []; for (var i = 0; i < a.length; i++) out.push(a[i]); out.join()"
        ),
        "4,5,3,4,5"
    );
    assert_eq!(
        ok(
            "var a = new Int8Array([1, 2, 3]); var w = a.with(-1, 9); [a.join(), w.join(), a.toReversed().join(), a.toSorted(function (x, y) { return y - x; }).join(), a.reverse() === a, a.join()].join(' ')"
        ),
        "1,2,3 1,2,9 3,2,1 3,2,1 true 3,2,1"
    );
    assert_eq!(
        ok(
            "var a = new Int16Array([7, 8]); var r = []; for (var p of a.entries()) r.push(p.join(':')); for (var k of a.keys()) r.push(k); r.join()"
        ),
        "0:7,1:8,0,1"
    );
    assert_eq!(
        ok(
            "var r = []; var a = Int8Array.of(1, 2); r.push(a.length, a instanceof Int8Array, Int8Array.from([4, 5], function (x) { return x * 2; }).join()); r.join('|')"
        ),
        "2|true|8,10"
    );
    assert_eq!(
        ok(
            "var a = new Float64Array(3); [a.length, a.byteLength, a.byteOffset, a.hasOwnProperty('byteLength')].join()"
        ),
        "3,24,0,false"
    );
}

#[test]
fn integer_indexed_reads_never_consult_the_prototype_for_numeric_keys() {
    // §10.4.5.4 [[Get]]: a canonical numeric key is an element read, so a
    // prototype property with that name is not reached.
    assert_eq!(
        ok(
            "var a = new Int8Array(2); Object.defineProperty(Object.getPrototypeOf(Int8Array.prototype), '1.5', { get: function () { throw new Error('reached'); } }); [a['1.5'], a[-0], a[2], a['01']].join()"
        ),
        ",0,,"
    );
}

#[test]
fn array_and_object_members_report_the_spec_lengths() {
    assert_eq!(
        ok(
            "[Array.prototype.concat.length, Array.prototype.unshift.length, Object.setPrototypeOf.length, Object.hasOwn.length, Object.prototype.__defineGetter__.length, DataView.prototype.setFloat16.length].join()"
        ),
        "1,1,2,2,2,2"
    );
    // `indexOf` reports `+0` for a `-0` start.
    assert_eq!(ok("Object.is([1].indexOf(1, -0), 0)"), "true");
}

#[test]
fn define_property_rejects_a_non_object_target_or_descriptor() {
    // §20.1.2.4 step 1 and §6.2.6.5 step 1: a primitive target, and a descriptor
    // that is not an object (undefined included), are TypeErrors.
    assert_eq!(
        ok(
            "var r = []; try { Object.defineProperty(1, 'x', {}); } catch (e) { r.push(e.name); } try { Object.defineProperty(null, 'x', {}); } catch (e) { r.push(e.name); } try { Object.defineProperty({}, 'x', undefined); } catch (e) { r.push(e.name); } r.join()"
        ),
        "TypeError,TypeError,TypeError"
    );
    assert_eq!(
        ok(
            "var r = []; try { Object.create(1); } catch (e) { r.push(e.name); } try { Object.create({}, { prop: undefined }); } catch (e) { r.push(e.name); } r.join()"
        ),
        "TypeError,TypeError"
    );
}

#[test]
fn object_create_defines_the_properties_it_is_given() {
    assert_eq!(
        ok(
            "var o = Object.create({ inherited: 1 }, { x: { value: 2, enumerable: true }, y: { get: function () { return 3; } } }); [o.x, o.y, o.inherited, Object.keys(o).join()].join()"
        ),
        "2,3,1,x"
    );
}

#[test]
fn non_configurable_properties_accept_only_the_allowed_redefinitions() {
    // A writable, non-configurable data property takes a new value.
    assert_eq!(
        ok(
            "var o = {}; Object.defineProperty(o, 'x', { value: 1, writable: true }); Object.defineProperty(o, 'x', { value: 2 }); o.x"
        ),
        "2"
    );
    // A read-only one keeps its value, and a different value is a TypeError.
    assert_eq!(
        ok(
            "var o = {}; Object.defineProperty(o, 'x', { value: 1 }); var r; try { Object.defineProperty(o, 'x', { value: 2 }); } catch (e) { r = e.name; } [r, o.x].join()"
        ),
        "TypeError,1"
    );
    // It cannot become configurable, but re-stating its value is a no-op.
    assert_eq!(
        ok(
            "var o = {}; Object.defineProperty(o, 'x', { value: 1 }); var r = []; try { Object.defineProperty(o, 'x', { configurable: true }); } catch (e) { r.push(e.name); } Object.defineProperty(o, 'x', { value: 1 }); r.push(o.x); r.join()"
        ),
        "TypeError,1"
    );
    // A non-extensible object takes no new property.
    assert_eq!(
        ok(
            "var o = Object.preventExtensions({}); var r; try { Object.defineProperty(o, 'x', { value: 1 }); } catch (e) { r = e.name; } [r, 'x' in o].join()"
        ),
        "TypeError,false"
    );
}

#[test]
fn a_generic_descriptor_keeps_an_existing_accessor() {
    assert_eq!(
        ok(
            "var o = { get x() { return 7; } }; Object.defineProperty(o, 'x', { enumerable: false }); [o.x, Object.getOwnPropertyDescriptor(o, 'x').enumerable, typeof Object.getOwnPropertyDescriptor(o, 'x').get].join()"
        ),
        "7,false,function"
    );
}

#[test]
fn optional_member_access_short_circuits_the_whole_chain() {
    assert_eq!(ok("var a = null; String(a?.b)"), "undefined");
    assert_eq!(ok("var a = null; String(a?.b.c.d)"), "undefined");
    assert_eq!(ok("var a = {b: {c: 4}}; a?.b.c"), "4");
    assert_eq!(ok("var a; String(a?.[0])"), "undefined");
    assert_eq!(ok("var a = [7]; a?.[0]"), "7");
    assert_eq!(ok("var o = {a: null}; String(o.a?.b?.c)"), "undefined");
}

#[test]
fn optional_call_keeps_the_receiver_and_skips_arguments() {
    assert_eq!(
        ok("var o = {n: 3, f() { return this.n; }}; o.f?.() + o?.f()"),
        "6"
    );
    assert_eq!(ok("var o = {}; String(o.f?.())"), "undefined");
    assert_eq!(ok("var hits = 0; var o = {}; o.f?.(hits++); hits"), "0");
    // Not an optional call: the argument runs first, then the missing callee throws.
    assert_eq!(
        ok(
            "var hits = 0; var o = {}; var r; try { o?.f(hits++); r = 'no'; } catch (e) { r = e.name; } r + hits"
        ),
        "TypeError1"
    );
    assert_eq!(ok("var f; String(f?.(1))"), "undefined");
}

#[test]
fn calling_a_nullish_or_primitive_callee_throws_after_the_arguments() {
    // ECMA-262 13.3.6.1: only an optional call short-circuits; every other
    // callee that is not callable is a TypeError, and the arguments run first.
    for source in [
        "var f; f(1)",
        "var n = null; n()",
        "var o = {}; o.missing()",
        "var five = 5; five()",
        "var s = 'x'; s.call(1)",
        "var t; t`x`",
    ] {
        assert_eq!(
            ok(&format!(
                "var r; try {{ {source}; r = 'no'; }} catch (e) {{ r = e.name; }} r"
            )),
            "TypeError",
            "{source}"
        );
    }
    assert_eq!(
        ok("var hits = 0; var f; var r; try { f(hits++); } catch (e) { r = e.name; } r + hits"),
        "TypeError1"
    );
    assert_eq!(
        ok("var five = 5; var r; try { five?.(); r = 'no'; } catch (e) { r = e.name; } r"),
        "TypeError"
    );
}

#[test]
fn optional_chain_does_not_swallow_errors_after_the_guard() {
    let error = eval("var a = {b: null}; a?.b.c").expect_err("b is null");
    assert_eq!(error.kind(), JsErrorKind::Type);
}

#[test]
fn optional_chain_ends_at_a_group_and_the_conditional_operator_still_parses() {
    assert_eq!(ok("var a = null; (a?.b) === undefined"), "true");
    assert_eq!(ok("var a = true; a?.5:1"), "0.5");
    assert_eq!(ok("var x = 1; x ?.5 : 2"), "0.5");
}

#[test]
fn function_parameters_destructure() {
    assert_eq!(
        ok("(function({a, b}) { return a + b; })({a: 1, b: 2})"),
        "3"
    );
    assert_eq!(ok("(function([a, b]) { return a + b; })([1, 2])"), "3");
    assert_eq!(
        ok("(function({a, b} = {a: 5, b: 1}) { return a + b; })()"),
        "6"
    );
    assert_eq!(
        ok(
            "(function(x, {y, z: [w]}, ...r) { return x + y + w + r.length; })(1, {y: 2, z: [3]}, 9, 9)"
        ),
        "8"
    );
    assert_eq!(
        ok("function f({a = 4, ...rest}) { return a + Object.keys(rest).join(); } f({b: 1})"),
        "4b"
    );
    assert_eq!(ok("({m({a}) { return a; }}).m({a: 7})"), "7");
    assert_eq!(
        ok("class K { m([a, b]) { return b; } } new K().m([1, 2])"),
        "2"
    );
}

#[test]
fn math_has_its_constants_and_functions() {
    assert_eq!(ok("Math.PI.toFixed(5)"), "3.14159");
    assert_eq!(ok("Math.E.toFixed(3)"), "2.718");
    assert_eq!(ok("Math.sin(0) + Math.cos(0)"), "1");
    assert_eq!(ok("Math.atan2(1, 1).toFixed(4)"), "0.7854");
    assert_eq!(
        ok("Math.log(Math.E) + Math.log2(8) + Math.log10(1000)"),
        "7"
    );
    assert_eq!(ok("Math.exp(0)"), "1");
    assert_eq!(
        ok("[Math.sign(-3), Math.sign(0), Math.sign(2), String(Math.sign(NaN))].join()"),
        "-1,0,1,NaN"
    );
    assert_eq!(
        ok("[Math.trunc(-1.7), Math.trunc(1.7), Math.cbrt(27)].join()"),
        "-1,1,3"
    );
    assert_eq!(ok("Math.hypot(3, 4)"), "5");
    assert_eq!(ok("Math.hypot()"), "0");
    assert_eq!(ok("Math.imul(0xffffffff, 5)"), "-5");
    assert_eq!(ok("Math.clz32(1)"), "31");
    assert_eq!(ok("Math.fround(5.5)"), "5.5");
}

#[test]
fn math_min_max_coercion_and_pow_special_values() {
    assert_eq!(
        ok(r"
        var log = [];
        var a = {valueOf(){log.push('a');return NaN}};
        var b = {valueOf(){log.push('b');return 5}};
        var c = {valueOf(){log.push('c');throw 9}};
        var result = [Number.isNaN(Math.max(a,b)),log.join('')];
        try {Math.min(a,c)} catch (e) {result.push(e,log.join(''))}
        result.concat([
            Object.is(Math.min(0,-0),-0),Object.is(Math.min(-0,0),-0),
            Object.is(Math.max(0,-0),0),Object.is(Math.max(-0,0),0),
            Number.isNaN(Math.pow(1,NaN)),Number.isNaN(Math.pow(-1,Infinity)),
            Number.isNaN(Math.pow(1,-Infinity)),Math.pow(NaN,0)
        ]).join('|')
    "),
        "true|ab|9|abac|true|true|true|true|true|true|true|1"
    );
}

#[test]
fn math_sum_precise_iterators_and_abrupt_completions() {
    assert_eq!(
        ok(r"
        var events = [];
        var make = mode => ({
            [Symbol.iterator]() {
                events.push('iterator');
                var n=0;
                return {
                    get next() {
                        events.push('get next');
                        return function() {
                            events.push('next');
                            if (mode === 'next') throw 12;
                            if (++n === 1) return {done:false,value:NaN};
                            if (mode === 'done') return {get done(){throw 13}};
                            if (mode === 'value') return {done:false,get value(){throw 14}};
                            if (mode === 'bad') return {done:false,value:{valueOf(){throw 15}}};
                            return {done:true};
                        };
                    },
                    return(){events.push('close');throw 17}
                };
            }
        });
        var out = [];
        for(var mode of ['next','done','value','bad','ok']){
            events.length = 0;
            try {out.push(String(Math.sumPrecise(make(mode))))}
            catch(e){out.push(e.name || e)}
            out.push(events.join(','));
        }
        Number.prototype[Symbol.iterator] = function() {'use strict';out.push(typeof this);return [this,2].values()};
        out.push(Math.sumPrecise(5));
        Object.defineProperty(Boolean.prototype,Symbol.iterator,{get:function(){
            'use strict';out.push(typeof this);return function(){'use strict';out.push(typeof this);return [2,3].values()};
        }});
        out.push(Math.sumPrecise(true));
        var inherited=Object.create(new Proxy({}, {get(t,k,r){
            if(k===Symbol.iterator)return function(){return [8,9].values()};
        }}));
        out.push(Math.sumPrecise(inherited));
        out.join('|')
    "),
        "12|iterator,get next,next|13|iterator,get next,next,next|14|iterator,get next,next,next|TypeError|iterator,get next,next,next,close|NaN|iterator,get next,next,next|number|7|boolean|boolean|5|17"
    );
}

#[test]
fn math_sum_precise_binary64_rounding_and_special_values() {
    assert_eq!(
        ok(r"
        [
            Math.sumPrecise([1e300,1,-1e300]),
            Math.sumPrecise([Number.MAX_VALUE,Number.MAX_VALUE,-Number.MAX_VALUE])===Number.MAX_VALUE,
            Math.sumPrecise([Number.MAX_VALUE,Number.MAX_VALUE])===Infinity,
            Math.sumPrecise([Number.MAX_VALUE,2**969])===Number.MAX_VALUE,
            Math.sumPrecise([Number.MAX_VALUE,2**970])===Infinity,
            Math.sumPrecise([1,2**-53])===1,
            Math.sumPrecise([1,2**-53,Number.MIN_VALUE])===1+Number.EPSILON,
            Math.sumPrecise([1+Number.EPSILON,2**-53])===1+2*Number.EPSILON,
            Math.sumPrecise([Number.MIN_VALUE,Number.MIN_VALUE])===2*Number.MIN_VALUE,
            Math.sumPrecise([-Number.MIN_VALUE,Number.MIN_VALUE,-Number.MIN_VALUE])===-Number.MIN_VALUE,
            Object.is(Math.sumPrecise([]),-0),
            Object.is(Math.sumPrecise([-0,-0]),-0),
            Object.is(Math.sumPrecise([-0,0]),0),
            Object.is(Math.sumPrecise([1,-1]),0),
            Number.isNaN(Math.sumPrecise([Infinity,-Infinity])),
            Math.sumPrecise([-Infinity,Number.MAX_VALUE])===-Infinity
        ].join('|')
    "),
        "1|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true"
    );
}

#[test]
fn math_round_matches_the_specification() {
    assert_eq!(ok("Math.round(0.49999999999999994)"), "0");
    assert_eq!(ok("Math.round(2.5)"), "3");
    assert_eq!(ok("Math.round(-2.5)"), "-2");
    assert_eq!(ok("1 / Math.round(-0.2)"), "-Infinity");
}

#[test]
fn number_predicates_do_not_coerce() {
    assert_eq!(
        ok(
            "[Number.isInteger(5), Number.isInteger(5.5), Number.isInteger('5'), Number.isInteger(Infinity)].join()"
        ),
        "true,false,false,false"
    );
    assert_eq!(
        ok("[Number.isFinite(1), Number.isFinite('1'), Number.isFinite(1/0)].join()"),
        "true,false,false"
    );
    assert_eq!(
        ok("[Number.isNaN(NaN), Number.isNaN('x'), Number.isNaN(1)].join()"),
        "true,false,false"
    );
    assert_eq!(
        ok("[Number.isSafeInteger(2**53), Number.isSafeInteger(2**53 - 1)].join()"),
        "false,true"
    );
}

#[test]
fn array_from_and_collections_use_the_iteration_protocol() {
    assert_eq!(ok("Array.from(new Set([1, 2, 2])).join()"), "1,2");
    assert_eq!(ok("Array.from(new Map([[1, 'a']]).values()).join()"), "a");
    assert_eq!(
        ok("Array.from([1, 2].values(), function (x) { return x * 2; }).join()"),
        "2,4"
    );
    assert_eq!(ok("Array.from({length: 2}).length"), "2");
    assert_eq!(ok("Array.from(5).length"), "0");
    assert_eq!(
        ok(
            "var it = { [Symbol.iterator]() { var i = 0; return { next() { return i < 3 ? {value: i++, done: false} : {done: true}; } }; } }; Array.from(it).join()"
        ),
        "0,1,2"
    );
    assert_eq!(ok("new Set([1, 2].values()).size"), "2");
    assert_eq!(ok("new Map(new Map([[1, 2]]).entries()).get(1)"), "2");
    assert_eq!(ok("new Set('aab').size"), "2");
    assert_eq!(eval("new Set(5)").unwrap_err().kind(), JsErrorKind::Type);
}

#[test]
fn regexp_named_groups_and_lookbehind_at_the_script_level() {
    assert_eq!(
        ok(
            "var m = /(?<y>\\d{4})-(?<m>\\d\\d)/.exec('on 2020-05'); m.groups.y + '/' + m.groups.m + '/' + m.index"
        ),
        "2020/05/3"
    );
    assert_eq!(ok("String(/a/.exec('a').groups)"), "undefined");
    assert_eq!(
        ok("'2020-05'.replace(/(?<y>\\d+)-(?<m>\\d+)/, '$<m>/$<y>')"),
        "05/2020"
    );
    assert_eq!(
        ok(
            "'a1'.replace(/(?<d>\\d)/, function (m, p1, offset, whole, groups) { return '[' + groups.d + offset + ']'; })"
        ),
        "a[11]"
    );
    assert_eq!(ok("'$10 $20'.match(/(?<=\\$)\\d+/g).join()"), "10,20");
    assert_eq!(
        ok("'abcdefghijkl'.replace(/(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)/, '$11-$1')"),
        "k-al"
    );
    assert_eq!(ok("/\\p{L}+/u.exec('héllo!')[0]"), "héllo");
}

#[test]
fn long_inputs_do_not_overflow_the_native_stack() {
    // A run of one character class is matched iteratively, however long.
    assert_eq!(ok("'a'.repeat(200000).replace(/a*/, 'x')"), "x");
    assert_eq!(ok("/^[^\\n]*$/.test('line '.repeat(40000))"), "true");
    // A group body recurses, so it has a bound; inside it the answer is right...
    assert_eq!(ok("/^(?:a|b)*$/.test('ab'.repeat(4000))"), "true");
    // ...and beyond it the match fails instead of taking the process down.
    assert_eq!(
        ok("typeof /^(?:a|b)*$/.test('ab'.repeat(200000))"),
        "boolean"
    );
}

#[test]
fn for_let_gives_each_iteration_its_own_binding() {
    assert_eq!(
        ok(
            "var fs = []; for (let i = 0; i < 3; i++) fs.push(function () { return i; }); fs.map(function (f) { return f(); }).join()"
        ),
        "0,1,2"
    );
    assert_eq!(
        ok(
            "var fs = []; for (let i = 0, j = 10; i < 2; i++, j++) fs.push(function () { return i + j; }); fs.map(function (f) { return f(); }).join()"
        ),
        "10,12"
    );
    assert_eq!(
        ok(
            "var fs = []; for (var i = 0; i < 3; i++) fs.push(function () { return i; }); fs.map(function (f) { return f(); }).join()"
        ),
        "3,3,3"
    );
}

#[test]
fn labeled_continue_and_break_target_the_labeled_loop() {
    assert_eq!(
        ok(
            "var n = 0; outer: for (var i = 0; i < 3; i++) { for (var j = 0; j < 3; j++) { if (j == 1) continue outer; n++; } } n + ',' + i"
        ),
        "3,3"
    );
    assert_eq!(
        ok(
            "var r = []; a: for (var i = 0; i < 3; i++) { b: for (var j = 0; j < 3; j++) { if (j == 1) continue a; if (i == 2) break a; r.push(i + '' + j); } } r.join()"
        ),
        "00,10"
    );
    assert_eq!(
        ok(
            "var s = 0, i = 0; w: while (i < 5) { i++; for (;;) { if (i % 2) continue w; s += i; break; } } s"
        ),
        "6"
    );
    assert_eq!(
        ok(
            "var n = 0; k: do { n++; for (var m of [1, 2]) { if (n < 3) continue k; } } while (n < 5); n"
        ),
        "5"
    );
    assert_eq!(ok("var n = 0; l: { n++; break l; n++; } n"), "1");
    assert_eq!(
        ok(
            "var o = []; q: for (var k in {a: 1, b: 2, c: 3}) { for (;;) { if (k == 'b') continue q; o.push(k); break; } } o.join()"
        ),
        "a,c"
    );
}

#[test]
fn computed_class_element_keys_run_to_property_key_in_source_order() {
    // §15.7.14 and §13.2.5.5: each computed key is converted with ToPropertyKey
    // (string hint, so user toString runs) as soon as it is evaluated.
    assert_eq!(
        ok(
            "var key = { toString() { return 'named'; } }; class C { [key]() { return 1; } static [key] = 2; } [new C().named(), C.named].join()"
        ),
        "1,2"
    );
    assert_eq!(
        ok(
            "var log = []; class C { [{ toString() { log.push('b'); return 'x'; } }]() {} [log.push('c')]() {} } log.join()"
        ),
        "b,c"
    );
    assert_eq!(
        ok("class C { [() => 1]() { return 7; } } new C()[String(() => 1)]()"),
        "7"
    );
    assert_eq!(
        ok(
            "var r; try { class C { [{ toString: 1, valueOf: 2 }]() {} } } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn static_blocks_can_name_their_class() {
    assert_eq!(
        ok("class B { static #x = 1; static { B.y = B.#x + 1; } } B.y"),
        "2"
    );
    assert_eq!(
        ok(
            "class C { static a = 1; static { var local = C.a + 1; C.b = local; } } C.b + ',' + typeof local"
        ),
        "2,undefined"
    );
}

#[test]
fn subclasses_of_built_ins_are_instances_of_themselves() {
    assert_eq!(
        ok(
            "class E extends Error { constructor(m) { super(m); this.name = 'E'; } } var e = new E('hi'); \
            [e instanceof E, e instanceof Error, e.message, e.name, String(e), Object.prototype.toString.call(e)].join()"
        ),
        "true,true,hi,E,E: hi,[object Error]"
    );
    assert_eq!(
        ok(
            "class M extends Map { get2(k) { return this.get(k) * 2; } } var m = new M([[1, 5]]); \
            [m instanceof M, m instanceof Map, m.get2(1), m.size].join()"
        ),
        "true,true,10,1"
    );
    assert_eq!(
        ok(
            "class A extends Array { sum() { return this.reduce(function (a, b) { return a + b; }, 0); } } \
            var a = new A(); a.push(1, 2, 3); [a instanceof A, Array.isArray(a), a.length, a.sum()].join()"
        ),
        "true,true,3,6"
    );
    assert_eq!(
        ok(
            "class P extends Promise {} var p = new P(function (r) { r(1); }); [p instanceof P, p instanceof Promise].join()"
        ),
        "true,true"
    );
    assert_eq!(
        ok(
            "class CE extends Event { constructor(t, d) { super(t); this.detail = d; } } var e = new CE('x', 7); \
            [e instanceof CE, e instanceof Event, e.type, e.detail].join()"
        ),
        "true,true,x,7"
    );
    assert_eq!(
        ok(
            "class T extends TypeError {} class U extends T {} var u = new U('z'); \
            [u instanceof U, u instanceof T, u instanceof TypeError, u instanceof Error, u.message].join()"
        ),
        "true,true,true,true,z"
    );
}

#[test]
fn a_catch_parameter_may_be_a_destructuring_pattern() {
    assert_eq!(
        ok(
            "var r; try { throw {message: 'm', code: 7}; } catch ({ message, code: c }) { r = message + c; } r"
        ),
        "m7"
    );
    assert_eq!(
        ok("var r; try { throw [1, [2]]; } catch ([a, [b = 9]]) { r = a + b; } r"),
        "3"
    );
    // A default can read an earlier name of the same pattern.
    assert_eq!(
        ok("var r; try { throw {}; } catch ({ x = 4, y = x + 1 }) { r = y; } r"),
        "5"
    );
}

#[test]
fn destructuring_a_null_catch_parameter_throws_a_type_error() {
    assert_eq!(
        ok(
            "var r; try { try { throw null; } catch ({ a }) { r = 'no'; } } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn a_generator_catch_parameter_may_be_a_destructuring_pattern() {
    assert_eq!(
        ok(r"
            function* g() {
                try { yield 1; throw { v: 'thrown' }; } catch ({ v }) { yield v; }
            }
            var it = g(); it.next(); it.next().value
        "),
        "thrown"
    );
}

#[test]
fn catch_parameter_closures_keep_the_outer_lexical_environment() {
    assert_eq!(
        ok(r"
            let color='outer', first, second;
            try { throw {}; }
            catch ({make = () => color}) {
                first = make;
                let color = 'inner';
                second = () => color;
            }
            [first(),second(),color].join('|')
        "),
        "outer|inner|outer"
    );
    assert_eq!(
        ok(r"
            let color='outer';
            function* gen() {
                try { yield 0; throw {}; }
                catch ({ make = () => color }) {
                    let color = 'inner';
                    yield make;
                    yield () => color;
                }
            }
            let it = gen(); it.next();
            let first=it.next().value, second=it.next().value;
            [first(),second(),it.next().done,color].join('|')
        "),
        "outer|inner|true|outer"
    );
    assert_eq!(
        ok(r"
            let a = 7, result;
            try { try { throw {}; } catch ({x = y, y = 3}) { result = 'bad'; } }
            catch(e) { result=e.name; }
            [a,result].join('|')
        "),
        "7|ReferenceError"
    );
}

#[test]
fn try_statement_updates_empty_abrupt_completions_to_undefined() {
    assert_eq!(
        ok(r"
            [
                eval('17; while (true) { 23; try { break; } finally {} }'),
                eval('17; while (true) { 23; try { throw 1; } catch { break; } }'),
                eval('17; while (true) { 23; try {} finally { break; } }'),
                eval('17; while (true) { 23; try {} finally { 41; break; } }'),
                eval('17; do { 23; try { continue; } finally {} } while(false)'),
                eval('17; do { 23; try { 41; } finally { 51; } } while(false)')
            ].map(String).join('|')
        "),
        "undefined|undefined|undefined|41|undefined|41"
    );
}

#[test]
fn debugger_statement_without_active_debugger_preserves_completion() {
    assert_eq!(ok("42; debugger;"), "42");
    assert_eq!(ok("function f(){ debugger; return 5; } f()"), "5");
    assert_eq!(ok("debugger\n23"), "23");
    for source in [r"deb\u0075gger;", "debugger 1;", "var debugger = 1;"] {
        assert_eq!(eval(source).unwrap_err().kind(), JsErrorKind::Syntax);
    }
}

#[test]
fn suspended_with_preserves_object_environment_and_hides_temporaries() {
    assert_eq!(
        ok(r"
            var scope = new Proxy({ n: 4, '%t0': 999 }, {
                has(target, key) {
                    if (String(key).startsWith('%')) throw 'internal key';
                    return Reflect.has(target,key);
                }
            });
            function* gen() {
                var n = 1;
                with(scope) {
                    yield n;
                    yield (yield 10) + n;
                }
                yield n;
            }
            var it=gen();
            [it.next().value,it.next().value,it.next(5).value,
                it.next().value,it.next().done].join('|')
        "),
        "4|10|9|1|true"
    );
    assert_eq!(
        ok(r"
            function* gen() {
                var n=3;
                while (true) { with({n:9}) {yield n; break;} }
                yield n;
                try { with({n:7}) {yield n; throw 5;} }
                catch(e){yield n+e}
            }
            let it=gen();
            [it.next().value,it.next().value,it.next().value,
                it.next().value,it.next().done].join('|')
        "),
        "9|3|7|8|true"
    );
    assert_eq!(
        ok(r"
            [
              eval('5; do { 6; with({}) {break;} } while(false)'),
              eval('5; do { 6; with({}) {7;continue;} } while(false)')
            ].map(String).join('|')
        "),
        "undefined|7"
    );
}

#[test]
fn private_reads_and_brand_checks_use_the_resumed_receiver() {
    assert_eq!(
        ok(r"
            class Box {
                #n=3;
                static *has(){return #n in (yield)}
                static *read(){return (yield).#n}
                *write(){(yield).#n = (yield 'value'); return this.#n;}
            }
            let obj=new Box(), a=Box.has(), b=Box.has(), c=Box.read(), d=obj.write();
            a.next(); b.next(); c.next(); d.next();
            let res=[a.next(obj).value,b.next({}).value,c.next(obj).value,d.next(obj).value,d.next(8).value];
            c=Box.read();c.next();
            try{c.next({});}catch(e){res.push(e.name)}
            res.join('|')
        "),
        "true|false|3|value|8|TypeError"
    );
}

#[test]
fn native_object_group_by_uses_real_property_keys_and_intrinsic_arrays() {
    assert_eq!(
        ok(r"
            let calls = 0, symbol = Symbol('token');
            let key = { [Symbol.toPrimitive](hint) { calls++; return hint==='string'?'__proto__':'bad'; } };
            let g=Object.groupBy([1,2,3,4,5,6], (v,i)=>[key,symbol,key,'constructor','\ud800','\ufffd'][i]);
            let props=Object.getOwnPropertyDescriptor(g,'__proto__');
            [Object.getPrototypeOf(g)===null, calls, g.__proto__.join(','),g[symbol][0],
             g.constructor[0],g['\ud800'][0],g['\ufffd'][0],
             props.enumerable,props.writable,props.configurable,
             Object.groupBy.name,Object.groupBy.length,
             Function.prototype.toString.call(Object.groupBy).includes('[native code]')].join('|')
        "),
        "true|2|1,3|2|4|5|6|true|true|true|groupBy|2|true"
    );
    assert_eq!(
        ok(r"
            let save=Object.create, push=Array.prototype.push, log;
            Object.create=()=>{throw 'created'};
            Array.prototype.push=()=>{throw 'pushed'};
            try {let g=Object.groupBy([1,2,3],n=>n%2); log=g[1].join(',')+'|'+g[0].join(',');}
            finally {Object.create=save;Array.prototype.push=push;}
            log
        "),
        "1,3|2"
    );
}

#[test]
fn grouping_closes_iterators_on_abrupt_callback_and_property_key_conversion() {
    assert_eq!(
        ok(r"
            let log=[];
            function* values(){try{yield 12; yield 23;}finally{log.push('close')}}
            let key={ [Symbol.toPrimitive](){log.push('coerce');throw 'key';} };
            try {Object.groupBy(values(),v=>{log.push(v);return key;});}catch(e){log.push(e)}
            try {Map.groupBy(values(),v=>{log.push(v);throw 'callback';});}catch(e){log.push(e)}
            let source={get [Symbol.iterator](){log.push('iterator');return values;}};
            try {Object.groupBy(source, null);}catch(e){log.push(e.name)}
            log.join('|')
        "),
        "12|coerce|close|key|12|close|callback|TypeError"
    );
    assert_eq!(
        ok(r"
            let a={}, b={};
            let map=Map.groupBy([a,b,a,NaN,NaN,-0,0],v=>v);
            [map.size,map.get(a).length,map.get(b).length,map.get(NaN).length,
             map.get(0).length,Object.is(Array.from(map.keys())[3],0)].join('|')
        "),
        "4|2|1|2|2|true"
    );
}

#[test]
fn for_of_assigns_identifier_member_and_destructuring_targets() {
    assert_eq!(
        ok("var x, out = []; for (x of [1, 2]) out.push(x); out.join()"),
        "1,2"
    );
    assert_eq!(
        ok(
            "var a, b, out = []; for ([a, b = 5] of [[1], [2, 3]]) out.push(a + ':' + b); out.join()"
        ),
        "1:5,2:3"
    );
    assert_eq!(
        ok("var o = {}, out = []; for (o.p of ['x']) out.push(o.p); out.join()"),
        "x"
    );
    assert_eq!(
        ok(
            "var x, out = []; for (x of [1, 2, 3]) { if (x == 2) continue; out.push(x); } out.join()"
        ),
        "1,3"
    );
}

#[test]
fn for_of_assignment_head_never_contributes_a_statement_completion() {
    assert_eq!(
        ok(r"[
            String(eval('var a; 1; for (a of [0]) { break; }')),
            String(eval('var b; 2; for (b of [0]) { 3; break; }')),
            String(eval('var a; 4; outer: do { for (a of [0]) { continue outer; } } while(false)')),
            String(eval('var b; 5; outer: do { for (b of [0]) { 6; continue outer; } } while(false)'))
        ].join(',')"),
        "undefined,3,undefined,6"
    );
    assert_eq!(
        ok("var x; String(eval('for ([x] of [[5]]) {}'))+','+x"),
        "undefined,5"
    );
}

#[test]
fn lexical_loop_head_patterns_preserve_real_bound_names_in_the_rhs_tdz() {
    assert_eq!(
        ok(r"
            let x='outside', y='outside';
            var probeExpr, probeDecl, probeBody, result=[];
            for (let [x, _=probeDecl=()=>x] of (probeExpr=()=>typeof x, [['inside']])) {
                probeBody=()=>x;
            }
            try {probeExpr();}catch(e){result.push(e.name);}
            result.push(probeDecl(),probeBody(),x);
            var probeIn;
            for (let [y] in (probeIn=()=>typeof y, {ab:1})) {result.push(y);}
            try {probeIn();}catch(e){result.push(e.name);}
            result.push(y);
            result.join(',')
        "),
        "ReferenceError,inside,inside,outside,a,ReferenceError,outside"
    );
    assert_eq!(
        thrown_name("let x=1; for (let [x] of [[x]]) {}"),
        "ReferenceError"
    );
    assert_eq!(
        thrown_name("let x=1; for (let {x} in x) {}"),
        "ReferenceError"
    );
}

#[test]
fn array_from_rejects_null_and_undefined_and_a_non_callable_mapper() {
    assert_eq!(
        ok("var r; try { Array.from(null); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(
        ok("var r; try { Array.from(undefined); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(
        ok("var r; try { Array.from([1], 5); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(ok("Array.from(new Set([1, 2])).join()"), "1,2");
}

#[test]
fn source_phase_import_calls_parse_and_only_other_import_forms_are_rejected() {
    assert_eq!(
        ok("var f = () => import.defer('./x.js'); typeof f"),
        "function"
    );
    assert_eq!(
        ok("var f = () => import.source('./x.js'); typeof f"),
        "function"
    );
    // The arguments are evaluated before the call, as for any call.
    assert_eq!(ok("var n = 0; import.defer(n++); n"), "1");
    // A bracketed argument allows `in` even inside a for-initializer.
    assert_eq!(
        ok("var p; for (p = import.defer('a' in {a: 1}); false;) {} typeof p"),
        "object"
    );
    assert_eq!(
        ok("var p; for (var q = Math.max('a' in {a: 1}); false;) {} typeof q"),
        "number"
    );
    for source in [
        "import.defer('./x.js', 'extra')",
        "import.defer('./x.js',)",
        "import.source('./x.js',)",
        "import.defer",
        "new import.defer('./x.js')",
        "new import.source('./x.js').x",
        "new import('./x.js')",
        "import.foo",
        "import.meta",
        "\\u0069mport.defer('./x.js')",
        "import.\\u0064efer('./x.js')",
    ] {
        assert_eq!(
            eval(source).unwrap_err().kind(),
            JsErrorKind::Syntax,
            "{source}"
        );
    }
    assert_eq!(
        ok("var r; try { new (import('')); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
}

#[test]
fn legacy_octal_string_escapes_take_up_to_three_digits_as_a_code_unit() {
    // Annex B.1.2: `\0` before a digit is still a LegacyOctalEscapeSequence, so
    // `\00` is NUL and `\0002` is NUL then "2". `\1`-`\7` are octal values, and
    // `\8` and `\9` stand for their own character.
    assert_eq!(ok("'\\00'.charCodeAt(0)"), "0");
    assert_eq!(ok("'1\\0002\\0003'.length"), "5");
    assert_eq!(ok("'1\\0002\\0003'.charCodeAt(2)"), "50");
    assert_eq!(
        ok("'\\08'.charCodeAt(0) + ',' + '\\08'.charCodeAt(1)"),
        "0,56"
    );
    assert_eq!(ok("'\\101'.charAt(0)"), "A");
    assert_eq!(ok("'\\7'.charCodeAt(0)"), "7");
    assert_eq!(ok("'\\400'.charCodeAt(0) + ',' + '\\400'.length"), "32,2");
    assert_eq!(ok("'\\8\\9'"), "89");
}

#[test]
fn string_positions_convert_with_to_integer_or_infinity() {
    // NaN is 0 (ToIntegerOrInfinity), so these read the first unit.
    assert_eq!(ok("'abc'.codePointAt(NaN)"), "97");
    assert_eq!(ok("'abc'.charAt(NaN)"), "a");
    assert_eq!(ok("'abc'.charCodeAt(NaN)"), "97");
    // An empty string has no unit at any index, and this must not panic.
    assert_eq!(ok("String(''.at(NaN))"), "undefined");
    assert_eq!(ok("'abc'.at(-0.5)"), "a");
    assert_eq!(ok("'ab'.repeat(2.9)"), "abab");
    assert_eq!(ok("'abc'.substr(-1)"), "c");
    assert_eq!(ok("'abc'.slice(NaN, 2)"), "ab");
}

#[test]
fn string_methods_call_valueof_on_object_arguments_and_keep_its_errors() {
    assert_eq!(
        ok("var n = 0; var p = {valueOf() { n++; return 1; }}; 'abc'.slice(p, p); n"),
        "2"
    );
    assert_eq!(
        ok(
            "var r; try { 'abc'.charAt({valueOf() { throw new TypeError('boom'); }}); } catch (e) { r = e.message; } r"
        ),
        "boom"
    );
    assert_eq!(ok("'abc'.charAt({valueOf() { return 2; }})"), "c");
    assert_eq!(ok("'ab'.repeat({valueOf() { return 3; }})"), "ababab");
    assert_eq!(ok("'x'.padStart({valueOf() { return 3; }}, 'ab')"), "abx");
    assert_eq!(ok("String.fromCharCode({valueOf() { return 65; }})"), "A");
    assert_eq!(
        ok("String.raw({raw: {length: '2', 0: 'a', 1: 'b'}}, 'X')"),
        "aXb"
    );
}

#[test]
fn starts_with_and_ends_with_honor_the_position() {
    assert_eq!(ok("'abc'.startsWith('b', 1)"), "true");
    assert_eq!(ok("'abc'.startsWith('a', 1)"), "false");
    assert_eq!(ok("'abc'.endsWith('ab', -1)"), "false");
    assert_eq!(ok("'abc'.endsWith('ab', 2)"), "true");
    assert_eq!(ok("'abc'.endsWith('c')"), "true");
    assert_eq!(ok("'abc'.startsWith('')"), "true");
    assert_eq!(ok("'abc'.startsWith(undefined)"), "false");
    assert_eq!(ok("'undefined'.startsWith()"), "true");
}

#[test]
fn from_code_point_rejects_invalid_points_with_a_range_error() {
    assert_eq!(
        ok("var r; try { String.fromCodePoint(-1); } catch (e) { r = e.name; } r"),
        "RangeError"
    );
    assert_eq!(
        ok("var r; try { String.fromCodePoint(1.5); } catch (e) { r = e.name; } r"),
        "RangeError"
    );
}

#[test]
fn split_limit_is_touint32_so_a_negative_limit_is_the_full_split() {
    assert_eq!(ok("'a,b,c'.split(',', -1).length"), "3");
    assert_eq!(ok("'a,b,c'.split(',', 2).join('|')"), "a|b");
    assert_eq!(ok("'a,b,c'.split(',', 0).length"), "0");
}

#[test]
fn to_precision_takes_to_integer_or_infinity_and_a_range_error() {
    assert_eq!(ok("(123.456).toPrecision(1.9)"), "1e+2");
    assert_eq!(
        ok("var r; try { (1).toPrecision(0); } catch (e) { r = e.name; } r"),
        "RangeError"
    );
}

#[test]
fn an_ordinary_object_with_no_primitive_value_throws_a_type_error() {
    assert_eq!(
        ok("var r; try { '' + Object.create(null); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(
        ok("var r; try { [1].flat(Object.create(null)); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
}

#[test]
fn a_line_terminator_before_a_postfix_operator_ends_the_statement() {
    // [no LineTerminator here] before `++`, and U+2028 is a line terminator.
    for source in [
        "var x = 0; x\n++;",
        "var x = 0; x\u{2028}++;",
        "var x = 0; x\u{2029}--;",
    ] {
        assert_eq!(
            eval(source).unwrap_err().kind(),
            JsErrorKind::Syntax,
            "{source}"
        );
    }
    assert_eq!(ok("var x = 0; x\n++x; x"), "1");
    assert_eq!(ok("var x = 0; x++\n x"), "1");
}

#[test]
fn a_parenthesized_identifier_target_does_not_name_the_function() {
    assert_eq!(ok("var fn; (fn) = function() {}; fn.name"), "");
    assert_eq!(ok("var g; g = function() {}; g.name"), "g");
    assert_eq!(ok("var h; ((h)) = () => 1; h.name"), "");
}

/// Early errors that must be reported when the script is parsed, before any of
/// it runs. Each group is paired with valid siblings in the tests below.
fn assert_early_syntax_errors(sources: &[&str]) {
    for source in sources {
        match eval(source) {
            Err(error) => assert_eq!(error.kind(), JsErrorKind::Syntax, "{source}"),
            Ok(value) => panic!("{source} should be a SyntaxError, got {value:?}"),
        }
    }
}

#[test]
fn use_strict_directive_is_refused_with_non_simple_parameters() {
    assert_early_syntax_errors(&[
        "function f(a = 1) { 'use strict'; }",
        "function f([a]) { 'use strict'; }",
        "function f({a}) { 'use strict'; }",
        "function f(...a) { 'use strict'; }",
        "(a = 1) => { 'use strict'; }",
        "({ m(a = 1) { 'use strict'; } })",
        "class C { m(a = 1) { 'use strict'; } }",
    ]);
    assert_eq!(ok("function f(a) { 'use strict'; return a; } f(4)"), "4");
    assert_eq!(ok("function f(a = 2) { return a; } f()"), "2");
    assert_eq!(ok("var g = (a = 3) => { return a; }; g()"), "3");
}

#[test]
fn class_field_initializers_reject_arguments_and_super_calls() {
    assert_early_syntax_errors(&[
        "class C { x = arguments; }",
        "class C { x = () => arguments; }",
        "class C { x = typeof arguments; }",
        "class C { static x = arguments; }",
        "class B {} class C extends B { x = super(); }",
        "class B {} class C extends B { x = () => super(); }",
    ]);
    assert_eq!(
        ok("class C { x = function() { return arguments.length; }; } new C().x()"),
        "0"
    );
    assert_eq!(
        ok("class B { m() { return 5; } } class C extends B { x = super.m(); } new C().x"),
        "5"
    );
}

#[test]
fn static_field_named_constructor_is_refused() {
    assert_early_syntax_errors(&[
        "class C { static constructor = 1; }",
        "class C { static 'constructor'; }",
    ]);
    assert_eq!(
        ok("class C { static constructor() { return 7; } } C.constructor()"),
        "7"
    );
}

#[test]
fn private_names_resolve_where_the_code_is_written() {
    // §9.2.1 and §15.7.14: a function reads `#name` through the class body it
    // was created in, however it is later called.
    assert_eq!(
        ok(
            "class C { #f = 'ok'; m() { let self = this; function inner() { return self.#f; } return inner(); } } new C().m()"
        ),
        "ok"
    );
    assert_eq!(
        ok("var g; class C { #x = 5; m() { g = () => this.#x; } } new C().m(); g()"),
        "5"
    );
    assert_eq!(
        ok(
            "class A { run(f) { return f(); } } class B { #x = 2; get() { return () => this.#x; } } new A().run(new B().get())"
        ),
        "2"
    );
}

#[test]
fn static_initializers_and_blocks_have_the_class_as_home_object() {
    assert_eq!(
        ok(
            "class A { static f() { return 'A'; } } class B extends A { static x = super.f(); } B.x"
        ),
        "A"
    );
    assert_eq!(
        ok(
            "class A { static f() { return 'a'; } } class B extends A { static { this.y = super.f(); } } B.y"
        ),
        "a"
    );
    assert_eq!(
        ok(
            "class A { static f() { return 'k'; } } class B extends A { static g = () => super.f(); } B.g()"
        ),
        "k"
    );
}

#[test]
fn class_expression_heritage_closures_see_the_inner_name() {
    assert_eq!(
        ok(
            "var probeBefore = function() { return C; }; var probeHeritage; var C = 'outside'; var cls = class C extends (probeHeritage = function() { return C; }, Object) { method() { return C; } }; [probeBefore(), probeHeritage() === cls, cls.prototype.method() === cls].join()"
        ),
        "outside,true,true"
    );
    assert_eq!(
        ok(
            "var r; function f() { try { var x = (class x extends x {}); } catch (e) { r = e.name; } return r; } f()"
        ),
        "ReferenceError"
    );
    // The heritage's `prototype` is read with [[Get]] once, and it must be an
    // object or null.
    assert_eq!(
        ok(
            "var calls = 0; var Base = function() {}.bind(); Object.defineProperty(Base, 'prototype', { get() { calls++; return null; }, configurable: true }); class C extends Base {} calls"
        ),
        "1"
    );
    assert_eq!(
        ok(
            "var r; var Base = function() {}.bind(); Object.defineProperty(Base, 'prototype', { get() { return 42; }, configurable: true }); try { class C extends Base {} } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn class_declarations_are_mutable_and_the_inner_name_is_separate() {
    // §15.7.14: the outer declaration is a `let`-style binding, while the inner
    // name is immutable and already live in the heritage (in its TDZ until the
    // constructor exists).
    assert_eq!(ok("class C {} C = 5; C"), "5");
    // NamedEvaluation names an anonymous class but gives it no inner binding,
    // so its methods read the outer variable.
    assert_eq!(
        ok("var C = class { m() { return C; } }; var D = C; C = null; D.prototype.m() === null"),
        "true"
    );
    assert_eq!(
        ok(
            "var probe; class C extends (probe = function() { return C; }, Object) {} var cls = C; C = null; probe() === cls"
        ),
        "true"
    );
    assert_eq!(
        ok("var r; try { var x = (class x extends x {}); } catch (e) { r = e.name; } r"),
        "ReferenceError"
    );
}

#[test]
fn class_elements_the_class_refuses_throw_and_private_targets_destructure() {
    // §15.7.14 and §7.3.8: a public element the class refuses (a static
    // `prototype`) is a TypeError, not a silent no-op.
    assert_eq!(
        ok("var r; try { class C { static ['prototype'] = 1; } } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(
        ok("var r; try { class C { static ['prototype']() {} } } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    // §13.15.5: a private member is a valid destructuring target.
    assert_eq!(
        ok("class C { #f; m() { [this.#f] = [7]; return this.#f; } } new C().m()"),
        "7"
    );
    assert_eq!(
        ok("class C { #f; m() { ({ a: this.#f } = { a: 8 }); return this.#f; } } new C().m()"),
        "8"
    );
    // The target reference is evaluated before the property is read, so a
    // `this` that is still uninitialized throws before the getter runs.
    assert_eq!(
        ok(
            "var r; class A {} class C extends A { #field; constructor() { var init = () => super(); var object = { get a() { init(); } }; ({ a: this.#field } = object); } } try { new C(); } catch (e) { r = e.name; } r"
        ),
        "ReferenceError"
    );
}

#[test]
fn class_accessor_arity_and_private_accessor_pairs_are_early_errors() {
    // §15.4.1 and §15.7.1: a getter takes no parameters, a setter exactly one
    // non-rest parameter, and a private getter/setter pair must share staticness.
    assert_early_syntax_errors(&[
        "class C { get a(p) {} }",
        "class C { get a(p = null) {} }",
        "class C { set a() {} }",
        "class C { set a(...p) {} }",
        "class C { get #a() {} static set #a(v) {} }",
        "class C { static get #a() {} set #a(v) {} }",
        "class C { static { class await {} } }",
    ]);
    assert_eq!(
        ok("class C { get #a() { return 4; } set #a(v) {} m() { return this.#a; } } new C().m()"),
        "4"
    );
    assert_eq!(
        ok("class C { set a(v = 1) { this.b = v; } } var c = new C(); c.a = undefined; c.b"),
        "1"
    );
}

#[test]
fn parameter_expressions_run_in_their_own_scope_apart_from_the_body_vars() {
    // §10.2.11 step 28: with a default initializer, body `var`s live in a separate
    // environment, so the closure in a parameter does not see them.
    assert_eq!(
        ok(
            "var x = 'outside'; var probeP, probeB; function f(_ = probeP = function() { return x; }) { var x = 'inside'; probeB = function() { return x; }; } f(); probeP() + ',' + probeB()"
        ),
        "outside,inside"
    );
    assert_eq!(
        ok(
            "var x = 'outside'; var probeP, probeB; function* g(_ = probeP = function() { return x; }) { var x = 'inside'; probeB = function() { return x; }; yield x; } g().next().value + ',' + probeP() + ',' + probeB()"
        ),
        "inside,outside,inside"
    );
    // A body `var` that shares a parameter's name starts with the argument's value.
    assert_eq!(
        ok("function f(a = 1) { var a; return a; } [f(), f(5)].join()"),
        "1,5"
    );
}

#[test]
fn class_fields_are_defined_through_define_own_property() {
    // §7.3.7 CreateDataPropertyOrThrow: a field on a proxy reaches its
    // `defineProperty` trap, and a field a frozen object refuses is a TypeError.
    assert_eq!(
        ok(
            "var log = []; var P = new Proxy({}, { defineProperty(t, k, d) { log.push(k + ':' + d.value); return Reflect.defineProperty(t, k, d); } }); class A { constructor() { return P; } } class B extends A { f = 7; } new B(); log.join()"
        ),
        "f:7"
    );
    assert_eq!(
        ok(
            "var r; class A { constructor() { return Object.freeze({}); } } class B extends A { f = 1; } try { new B(); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn class_constructor_own_keys_start_with_length_name_prototype() {
    // §10.2.5 and §15.7.14: a class constructor's own keys are `length`, `name`,
    // and `prototype`, and its static members follow them.
    assert_eq!(
        ok("class A { static method() {} } Object.getOwnPropertyNames(A).join()"),
        "length,name,prototype,method"
    );
    assert_eq!(
        ok("class B { static [String('length')]() {} } Object.getOwnPropertyNames(B).join()"),
        "length,name,prototype"
    );
}

#[test]
fn class_methods_have_no_prototype_and_accessors_take_prefixed_names() {
    // §15.4.4 and §15.4.5: a method, getter or setter is not a constructor, so
    // it has no `prototype`; an accessor is named with its `get` or `set` prefix.
    assert_eq!(
        ok(
            "class C { m() {} *g() {} get x() { return 1; } set x(v) {} } var d = Object.getOwnPropertyDescriptor(C.prototype, 'x'); [C.prototype.m.hasOwnProperty('prototype'), C.prototype.g.hasOwnProperty('prototype'), d.get.name, d.set.name].join()"
        ),
        "false,true,get x,set x"
    );
}

#[test]
fn private_elements_cannot_be_added_to_a_non_extensible_object() {
    // PrivateFieldAdd and PrivateMethodOrAccessorAdd: a base constructor that
    // sealed the instance leaves no room for the subclass's private elements.
    for source in [
        "class B { constructor(s) { if (s) Object.preventExtensions(this); } } class C extends B { #v = 1; } new C(true)",
        "class B { constructor(s) { if (s) Object.preventExtensions(this); } } class C extends B { #m() {} m() { return this.#m; } } new C(true)",
    ] {
        assert_eq!(
            ok(&format!(
                "var r; try {{ {source}; r = 'no'; }} catch (e) {{ r = e.name; }} r"
            )),
            "TypeError",
            "{source}"
        );
    }
    assert_eq!(
        ok(
            "class B { constructor(s) { if (s) Object.preventExtensions(this); } } class C extends B { #v = 1; v() { return this.#v; } } new C(false).v()"
        ),
        "1"
    );
}

#[test]
fn class_heritage_must_be_a_constructor() {
    // §15.7.14 step 6.a: IsConstructor(superclass) must hold. Arrows, methods,
    // generators, and async functions have no [[Construct]].
    for source in [
        "class C extends (() => {}) {}",
        "class C extends (async function () {}) {}",
        "class C extends (function* () {}) {}",
        "class C extends ({ m() {} }).m {}",
        "class A { m() {} } class C extends A.prototype.m {}",
    ] {
        assert_eq!(
            ok(&format!(
                "var r; try {{ {source} }} catch (e) {{ r = e.name; }} r"
            )),
            "TypeError",
            "{source}"
        );
    }
    assert_eq!(
        ok("function F() {} class C extends F {} new C() instanceof F"),
        "true"
    );
    assert_eq!(ok("class C extends Symbol {} typeof C"), "function");
}

#[test]
fn class_inner_name_rejects_assignment_in_members() {
    for source in [
        "class C { get x() { C = 42; } }; new C().x",
        "class C { set x(_) { C = 42; } }; new C().x = 15;",
        "(new (class C { get x() { C = 42; } })).x",
        "(new (class C { set x(_) { C = 42; } })).x = 15;",
    ] {
        assert_eq!(
            ok(&format!(
                "var r; try {{ {source} }} catch (e) {{ r = e.name; }} r"
            )),
            "TypeError",
            "{source}"
        );
    }
    assert_eq!(
        ok("var r; try { class C { m() { C = 42; } } new C().m(); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var r; try { class C { constructor() { C = 42; } } new C(); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn this_before_super_is_a_reference_error_in_every_position() {
    assert_eq!(
        ok(
            "class A {} class B extends A { constructor() { var e; try { this.p = 3; } catch (x) { e = x.name; } super(); this.r = e; } } new B().r"
        ),
        "ReferenceError"
    );
}

#[test]
fn super_property_reads_check_this_before_the_key_expression() {
    assert_eq!(
        ok(
            "var r; class A {} class B extends A { constructor() { try { super[super()]; } catch (e) { r = e.name; } super(); } } new B(); r"
        ),
        "ReferenceError"
    );
}

#[test]
fn super_references_take_their_base_before_the_key_converts() {
    // ECMA-262 13.3.7.1: the base is the home object's prototype as the reference is
    // made, so a key whose conversion changes the prototype does not move the base.
    assert_eq!(
        ok(
            "var result; var proto = { set p(v) { result = 'ok'; } }; var proto2 = { set p(v) { result = 'bad'; } }; var obj = { __proto__: proto, m() { super[key] = 10; } }; var key = { toString() { Object.setPrototypeOf(obj, proto2); return 'p'; } }; obj.m(); result"
        ),
        "ok"
    );
    assert_eq!(
        ok(
            "var proto3 = { p: 'readok' }; var proto4 = { p: 'readbad' }; var obj = { __proto__: proto3, m() { return super[key]; } }; var key = { toString() { Object.setPrototypeOf(obj, proto4); return 'p'; } }; obj.m()"
        ),
        "readok"
    );
    // A null base throws when the reference is read or written.
    assert_eq!(
        ok(
            "var o = { m() { return super.x; } }; Object.setPrototypeOf(o, null); var r; try { o.m(); } catch (e) { r = e.constructor.name; } r"
        ),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var o = { m() { super.zz = 1; } }; Object.setPrototypeOf(o, null); var r; try { o.m(); } catch (e) { r = e.constructor.name; } r"
        ),
        "TypeError"
    );
    // An uninitialized `this` throws before the key or the value runs.
    assert_eq!(
        ok(
            "var ran = 0; var r; class A {} class B extends A { constructor() { try { super[{ toString() { ran++; return 'x'; } }] = (ran++, 1); } catch (e) { r = e.name + ran; } super(); } } new B(); r"
        ),
        "ReferenceError0"
    );
}

#[test]
fn super_binds_this_once_after_the_parent_constructs() {
    // §13.3.7.1 steps 3-6: the arguments and the parent construction happen
    // before BindThisValue, which throws when `this` is already bound.
    assert_eq!(
        ok(
            "var calls = 0; function f() { calls++; return 3; } class A {} class B extends A { constructor() { super(); try { super(f()); } catch (e) { this.r = e.name; this.calls = calls; } } } var b = new B(); b.r + ',' + b.calls"
        ),
        "ReferenceError,1"
    );
}

#[test]
fn class_field_initializers_name_their_anonymous_functions() {
    // §15.7.10 and §8.4.5 NamedEvaluation: a field's anonymous function takes
    // the field's key, and a private field's `#name`.
    assert_eq!(
        ok(
            "class C { static #f = () => 1; static g = function() {}; static read() { return this.#f.name; } } C.read() + ',' + C.g.name"
        ),
        "#f,g"
    );
    assert_eq!(
        ok(
            "class D { h = () => 1; #p = function() {}; n() { return this.#p.name; } } var d = new D(); d.h.name + ',' + d.n()"
        ),
        "h,#p"
    );
}

#[test]
fn super_property_assignment_works_inside_a_field_arrow() {
    assert_eq!(
        ok(
            "class B { set prop(v) { this.stored = v; } } class C extends B { func = () => { super.prop = 'x'; }; } var c = new C(); c.func(); c.stored"
        ),
        "x"
    );
}

#[test]
fn super_call_in_an_arrow_inside_a_derived_constructor_runs_later() {
    assert_eq!(
        ok(
            "var iter = { [Symbol.iterator]() { return this; }, next() { return { done: false }; }, return() { this.f(); return { done: true }; } }; class C extends class {} { constructor() { iter.f = () => super(); for (var k of iter) { return; } } } var o = new C(); typeof o"
        ),
        "object"
    );
}

#[test]
fn a_throwing_field_initializer_restores_the_caller_environment() {
    assert_eq!(
        ok(
            "function make() { return class C { x = (() => { throw 1; })(); }; } \
            function g() { let q = 'Q'; try { new (make())(); } catch (e) {} return q; } g()"
        ),
        "Q"
    );
}

#[test]
fn private_names_must_be_declared_by_an_enclosing_class_body() {
    assert_early_syntax_errors(&[
        "this.#x;",
        "class C { constructor() { this.#x; } }",
        "class C { m() { return `${this.#y}`; } }",
        "class C extends (class { x = this.#foo; }) { #foo; }",
    ]);
    // A declaration may follow its use, and a nested class may use a name
    // declared by an enclosing class body.
    assert_eq!(
        ok("class C { m() { return this.#x; } #x = 9; } new C().m()"),
        "9"
    );
    assert_eq!(
        ok(
            "class C { #x = 3; m() { return class { g(o) { return o.#x; } }; } } new (new C().m())().g(new C())"
        ),
        "3"
    );
    assert_eq!(
        ok("class C { #x = 4; static has(o) { return #x in o; } } String(C.has(new C()))"),
        "true"
    );
}

#[test]
fn declarations_are_refused_where_only_a_statement_can_stand() {
    assert_early_syntax_errors(&[
        "while (false) const x = 1;",
        "for (;false;) let x = 1;",
        "if (true) class C {}",
        "do let x = 1; while (false);",
        "if (true) function* g() {}",
        "if (true) async function h() {}",
        "while (false) function f() {}",
        "while (false) l: function f() {}",
        "if (true) l: function f() {}",
        "while (false) let [a] = [1];",
    ]);
    // Sloppy code may put a plain function declaration in an `if` clause, and
    // `let` followed by a line break is an expression statement (ASI).
    assert_eq!(ok("var r = 'ok'; if (false) function f() {} r"), "ok");
    assert_eq!(ok("var r = 'none'; if (false) let \n r = 1; r"), "1");
}

#[test]
fn yield_is_an_operator_only_at_assignment_level_in_generators() {
    assert_early_syntax_errors(&[
        "function* g() { void yield; }",
        "function* g() { 1 + yield; }",
        "function* g() { ({ yield }); }",
        "function* g(a = yield) {}",
        "async function f(a = await 1) {}",
    ]);
    assert_eq!(
        ok(
            "function* g() { var x = yield 1; yield* [2]; return x; } var it = g(); it.next().value"
        ),
        "1"
    );
    assert_eq!(
        ok(
            "function* g() { return [yield, (yield 3)]; } var it = g(); it.next(); String(it.next(7).value)"
        ),
        "3"
    );
    // `yield +1` is a YieldExpression whose operand is the unary `+1`.
    assert_eq!(ok("function* g() { yield +1; } g().next().value"), "1");
    // Outside generators `yield` is an ordinary sloppy identifier.
    assert_eq!(ok("var yield = 5; yield + 1"), "6");
}

#[test]
fn escaped_reserved_words_are_never_identifiers_or_keywords() {
    assert_early_syntax_errors(&[
        "\\u0069f (true) {}",
        "var \\u0069f = 1;",
        "var x = { i\\u0066 } = { if: 42 };",
        "var o = { \\u0074his }; ",
        "var \\u0074his = 1;",
    ]);
    // Property names may spell a reserved word, escaped or not.
    assert_eq!(ok("var o = { \\u0069f: 4 }; o.if + o.\\u0069f"), "8");
    assert_eq!(ok("var l\\u0065t = 2; l\\u0065t"), "2");
}

#[test]
fn shorthand_properties_must_name_an_identifier_reference() {
    assert_early_syntax_errors(&[
        "({ if })",
        "({ this })",
        "({ 'a' })",
        "var { if } = {};",
        "async function f() { ({ await }); }",
    ]);
    assert_eq!(ok("var u = 1; ({ u, undefined: 2 }).u"), "1");
    assert_eq!(ok("var n = 3; var { n: m } = { n }; m"), "3");
}

#[test]
fn super_is_valid_only_where_its_method_context_allows_it() {
    assert_early_syntax_errors(&[
        "function f() { super.x; }",
        "function f() { super(); }",
        "({ m() { function f() { super.x; } } })",
        "class C { constructor() { super(); } }",
        "class B {} class C extends B { m() { super(); } }",
        "class B {} class C extends B { constructor(a = super()) {} }",
        "class C { static { super(); } }",
        "class C { x = super(); }",
        "class C { m() { return () => super(); } }",
        "class B {} class C extends B { get g() { super(); } }",
    ]);
    assert_eq!(
        ok(
            "class B { m() { return 1; } } class C extends B { constructor() { super(); this.v = super.m(); } } new C().v"
        ),
        "1"
    );
    assert_eq!(
        ok(
            "class B {} class C extends B { constructor() { var f = () => super(); f(); this.ok = true; } } String(new C().ok)"
        ),
        "true"
    );
    // Object literal methods may name `super` (the parse is what is checked here;
    // running `super` in an object literal method is not implemented).
    assert_eq!(
        ok("var o = { m() { return super.x; } }; 'parsed'"),
        "parsed"
    );
    assert_eq!(
        ok(
            "class B { static m() { return 2; } } class C extends B { static n() { return super.m(); } } C.n()"
        ),
        "2"
    );
    assert_eq!(
        ok("class B {} class C extends B { x = super.constructor === B; } String(new C().x)"),
        "true"
    );
}

#[test]
fn class_names_are_strict_code_even_in_sloppy_scripts() {
    assert_early_syntax_errors(&[
        "class let {}",
        "class static {}",
        "class arguments {}",
        "var C = class yield {};",
        "class l\\u0065t {}",
    ]);
    assert_eq!(ok("class C {} String(typeof C)"), "function");
}

#[test]
fn destructuring_assignment_targets_follow_the_pattern_grammar() {
    assert_early_syntax_errors(&[
        "[...x, y] = [];",
        "var x; [...x = 1] = [];",
        "var x; [...[x], y] = [];",
        "var x, y; ({...x, y} = {});",
        "var x; ({...{x}} = {});",
        "[1] = [];",
        "var x; ({a: 1} = {});",
        "var a; [a] += 1;",
        "for ([...x, y] of []) {}",
    ]);
    assert_eq!(ok("var a, b; [a, ...b] = [1, 2, 3]; b.length"), "2");
    assert_eq!(ok("var x; ({a: [x = 4] = []} = {}); x"), "4");
    assert_eq!(ok("var b; [, [b] = [5]] = [0, undefined]; b"), "5");
    assert_eq!(ok("var o = {}; [o.x, o['y']] = [1, 2]; o.x + o.y"), "3");
}

#[test]
fn break_and_continue_targets_must_enclose_them_in_the_same_function() {
    assert_early_syntax_errors(&[
        "foo: { break bar; }",
        "l: { continue l; }",
        "while (false) { break nope; }",
        "a: a: ;",
        "l: while (false) { (function() { continue l; }); }",
        "l: while (false) { (() => { break l; }); }",
        "switch (1) { case 1: (function() { break; }); }",
        "for (;;) { class C { static { break; } } }",
    ]);
    assert_eq!(
        ok(
            "var r = 0; outer: for (var i = 0; i < 3; i++) { inner: for (;;) { r++; break outer; } } r"
        ),
        "1"
    );
    assert_eq!(ok("var r = 0; blk: { r = 1; break blk; r = 2; } r"), "1");
    assert_eq!(
        ok("var r = 0; a: b: while (r < 2) { r++; continue a; } r"),
        "2"
    );
}

#[test]
fn class_static_blocks_are_function_like_for_control_flow_and_names() {
    assert_early_syntax_errors(&[
        "class C { static { return; } }",
        "class C { static { arguments; } }",
        "class C { static { () => arguments; } }",
        "class C { static { var await; } }",
        "class C { static { (x = await) => 0; } }",
        "class C { static { ({ await }); } }",
        "class C { static { l: { break l2; } } }",
    ]);
    assert_eq!(ok("class C { static { var x = 5; this.y = x; } } C.y"), "5");
}

#[test]
fn strict_class_code_refuses_reserved_identifier_references() {
    assert_early_syntax_errors(&[
        "class C { m() { return implements; } }",
        "class C { m() { return yield; } }",
        "class C { static { var x = package; } }",
    ]);
    // `eval` and `arguments` are ordinary references in strict code.
    assert_eq!(
        ok("class C { m() { var q = typeof eval; return q; } } 'ok'"),
        "ok"
    );
}

#[test]
fn a_statement_ends_at_a_semicolon_a_brace_the_end_or_a_line_break() {
    assert_early_syntax_errors(&[
        "var x = 1 y;",
        "var x = 1 var y = 2;",
        "x = 1 y = 2",
        "{ 1 2 }",
        "throw 1 2;",
    ]);
    assert_eq!(ok("var x = 1\nvar y = 2; x + y"), "3");
    assert_eq!(ok("var a = 1; var b = a\n++a; b"), "1");
    assert_eq!(ok("var r = 0; do r++; while (r < 3) r"), "3");
    assert_eq!(ok("var t = 0; { t = 5 } t"), "5");
}

#[test]
fn arrow_parameter_names_are_never_duplicated() {
    assert_early_syntax_errors(&[
        "var f = (a, a) => 1;",
        "var f = ([a, a]) => 1;",
        "var f = ({a}, a) => 1;",
    ]);
    assert_eq!(ok("var f = (a, b) => a + b; f(2, 3)"), "5");
}
#[test]
fn object_accessors_take_computed_names_and_install_accessor_slots() {
    assert_eq!(
        ok("var s = Symbol('k'); var o = { get [s]() { return 1; } }; typeof o[s]"),
        "number"
    );
    assert_eq!(
        ok(
            "var s = Symbol('k'); var o = { get [s]() { return 1; }, set [s](v) { this.hit = v; } }; o[s] = 5; String(o.hit)"
        ),
        "5"
    );
    assert_eq!(
        ok(
            "var o = { get ['a' + 'b']() { return 'ab'; }, set ['a' + 'b'](v) { this.v = v; } }; o.ab + (o.ab = 2)"
        ),
        "ab2"
    );
    assert_eq!(
        ok("var o = { get [1E+9]() { return 'g'; } }; o['1000000000']"),
        "g"
    );
}

#[test]
fn object_get_and_set_are_ordinary_names_before_a_separator() {
    assert_eq!(
        ok("var get = 1, set = 2; var o = { get, set }; o.get + o.set"),
        "3"
    );
    assert_eq!(
        ok("var o = { get() { return 4; }, set: 5 }; o.get() + o.set"),
        "9"
    );
}

#[test]
fn numeric_property_names_are_their_to_string_value() {
    assert_eq!(
        ok(
            "var o = { 1e21: 'a', 0.0000001: 'b', 0x10: 'c', .5: 'd' }; o['1e+21'] + o['1e-7'] + o['16'] + o['0.5']"
        ),
        "abcd"
    );
}

#[test]
fn class_modifiers_stop_at_a_line_break_where_the_grammar_requires_it() {
    assert_eq!(
        ok(
            "var i = new (class { async\n m() { return 1; } })(); String('async' in i) + ':' + typeof i.m"
        ),
        "true:function"
    );
    assert_eq!(
        ok("var C = class { get\n *g() { return 7; } }; new C().g().next().value"),
        "7"
    );
    assert_eq!(
        ok("var i = new (class { get\n x() { return 9; } })(); i.x"),
        "9"
    );
}

#[test]
fn a_star_after_get_or_set_and_malformed_shorthand_members_are_syntax_errors() {
    for source in [
        "class C { get *x() {} }",
        "class C { set *x(v) {} }",
        "({ get *x() {} })",
        "({ set *x(v) {} })",
        "({ async\nfoo() {} })",
        "({ null })",
        "({ 'a' })",
        "({ this })",
        "({ 1 })",
    ] {
        assert_eq!(
            eval(source).unwrap_err().kind(),
            JsErrorKind::Syntax,
            "{source}"
        );
    }
}

#[test]
fn computed_object_accessor_keys_parse_inside_a_for_initializer() {
    assert_eq!(
        ok(
            "var o, v; for (o = { get ['x' in {x: 1}]() { return 'hit'; } }; ; ) { v = o.true; break; } v"
        ),
        "hit"
    );
}
#[test]
fn with_reads_and_writes_consult_the_object_before_outer_scopes() {
    assert_eq!(ok("var r; with ({a: 1}) { r = a; } r"), "1");
    assert_eq!(ok("var o = {a: 1}; with (o) { a = 2; } o.a"), "2");
    assert_eq!(
        ok("var a = 0; var o = {}; with (o) { a = 5; } a + ':' + ('a' in o)"),
        "5:false"
    );
    assert_eq!(ok("var o = {n: 2}; with (o) { n++; n += 3; } o.n"), "6");
}

#[test]
fn with_resolves_inherited_properties_and_calls_with_the_object_as_this() {
    assert_eq!(ok("with ([1, 2, 3]) { join('-') }"), "1-2-3");
    assert_eq!(
        ok("var o = {f: function() { return this === o; }}; var r; with (o) { r = f(); } r"),
        "true"
    );
}

#[test]
fn with_honours_unscopables_before_the_object_property() {
    assert_eq!(
        ok(
            "var a = 'outer'; var o = {a: 'inner', [Symbol.unscopables]: {a: true}}; var r; with (o) { r = a; } r"
        ),
        "outer"
    );
}

#[test]
fn var_initializers_inside_with_write_the_object() {
    assert_eq!(
        ok("var o = {x: 1}; with (o) { var x = 2; } o.x + ':' + x"),
        "2:undefined"
    );
    assert_eq!(ok("var o = {}; with (o) { var y; } 'y' in o"), "false");
}

#[test]
fn functions_created_in_with_keep_the_scope_they_were_created_in() {
    assert_eq!(
        ok(
            "var o = {p: 'before'}; var f; with (o) { f = function() { return p; }; } o.p = 'after'; f()"
        ),
        "after"
    );
}

#[test]
fn typeof_and_delete_follow_the_with_object() {
    assert_eq!(
        ok("var o = {a: 1}; var r; with (o) { r = typeof a; } r"),
        "number"
    );
    assert_eq!(
        ok("var r; with ({}) { r = typeof nothingHere; } r"),
        "undefined"
    );
    assert_eq!(
        ok("var o = {a: 1}; with (o) { delete a; } 'a' in o"),
        "false"
    );
}

#[test]
fn with_assignment_target_is_resolved_before_the_value_is_evaluated() {
    // The target resolves to the object while it still has `x`; the value
    // then deletes that property, so the write creates it on the object.
    assert_eq!(
        ok("var o = {x: 1}; var x = 'g'; with (o) { x = (delete o.x, 2); } o.x + ':' + x"),
        "2:g"
    );
}

#[test]
fn with_restores_the_scope_when_its_body_throws() {
    assert_eq!(
        ok(
            "var a = 1; var o = {a: 2}; try { with (o) { a = 3; throw 1; } } catch (e) {} a + ':' + o.a"
        ),
        "1:3"
    );
}

#[test]
fn with_object_must_not_be_null_or_undefined() {
    let error = eval("with (null) {}").expect_err("null has no object form");
    assert_eq!(error.kind(), JsErrorKind::Type);
    let error = eval("with (undefined) x = 2").expect_err("undefined has no object form");
    assert_eq!(error.kind(), JsErrorKind::Type);
}

#[test]
fn with_is_an_early_error_in_strict_code() {
    for source in [
        "'use strict'; with ({}) {}",
        "'use strict'; function f() { with ({}) {} }",
        "function f() { 'use strict'; with ({}) {} }",
        "'use strict'; function f() { return function() { with ({}) {} }; }",
        "class C { m() { with ({}) {} } }",
    ] {
        let error = eval(source).expect_err("with is forbidden in strict code");
        assert_eq!(error.kind(), JsErrorKind::Syntax, "{source}");
    }
    assert_eq!(
        ok("function f() { var o = {a: 3}; with (o) return a; } f()"),
        "3"
    );
}

#[test]
fn with_completion_value_follows_its_body_and_a_let_body_ends_at_the_line_break() {
    assert_eq!(ok("1; with({}) { }"), "undefined");
    assert_eq!(ok("2; with({}) { 3; }"), "3");
    // `let` is an identifier here: the line break ends the statement, so the
    // assignment on the next line is a separate statement.
    assert_eq!(ok("if (false) { with ({}) let \n x = 1; } 'ok'"), "ok");
    assert_eq!(ok("if (false) { with ({}) let \n {} } 'ok'"), "ok");
    for source in [
        "if (false) { with ({}) let \n [a] = 0; }",
        "if (false) { with ({}) let x; }",
    ] {
        let error = eval(source).expect_err("let begins a declaration here");
        assert_eq!(error.kind(), JsErrorKind::Syntax, "{source}");
    }
}

#[test]
fn with_is_a_reserved_word_and_its_body_is_a_statement() {
    for source in [
        "var with = 1;",
        // An escaped spelling is not the keyword, and `with` is reserved.
        "w\\u0069th ({}) {}",
        "with ({}) let x;",
        "with ({}) const x = 1;",
        "with ({}) function f() {}",
        "with ({}) class C {}",
        "with ({}) label: function f() {}",
    ] {
        let error = eval(source).expect_err("not valid with syntax");
        assert_eq!(error.kind(), JsErrorKind::Syntax, "{source}");
    }
    assert_eq!(ok("var o = {with: 1}; o.with"), "1");
}

#[test]
fn a_block_comment_with_a_line_separator_allows_automatic_semicolon_insertion() {
    assert_eq!(ok("var a = 1 /*\u{2028}*/ var b = 2; a + b"), "3");
    assert_eq!(ok("var a = 1 /*\u{2029}*/ var b = 2; a + b"), "3");
    assert_eq!(
        eval("var a = 1 /* no break */ var b = 2;")
            .unwrap_err()
            .kind(),
        JsErrorKind::Syntax
    );
}

#[test]
fn an_escaped_of_is_not_the_for_of_keyword() {
    let error = eval("var x; for (x o\\u0066 []) ;").expect_err("escaped of");
    assert_eq!(error.kind(), JsErrorKind::Syntax);
    let error = eval("async function* f() { for await (var x o\\u0066 []) ; }")
        .expect_err("escaped of in for await");
    assert_eq!(error.kind(), JsErrorKind::Syntax);
}

#[test]
fn strict_code_refuses_eval_and_arguments_as_assignment_targets() {
    let error = eval("'use strict'; for ([arguments] of [[]]) ;").expect_err("strict target");
    assert_eq!(error.kind(), JsErrorKind::Syntax);
    let error = eval("'use strict'; arguments = 1;").expect_err("strict simple target");
    assert_eq!(error.kind(), JsErrorKind::Syntax);
    assert_eq!(ok("var arguments = 1; arguments = 2; arguments"), "2");
}

#[test]
fn generators_and_async_functions_are_not_constructors() {
    assert_eq!(
        eval("function* g() {} new g();").unwrap_err().kind(),
        JsErrorKind::Type
    );
    assert_eq!(
        eval("new (async function () {})();").unwrap_err().kind(),
        JsErrorKind::Type
    );
    assert_eq!(ok("function f() {} String(new f() instanceof f)"), "true");
}

#[test]
fn non_writable_symbol_keyed_properties_ignore_writes() {
    assert_eq!(
        ok(
            "var o = Object.defineProperty({}, Symbol.toStringTag, { value: 'x', writable: false }); o[Symbol.toStringTag] = 'y'; o[Symbol.toStringTag]"
        ),
        "x"
    );
    assert_eq!(
        ok(
            "var p = Object.defineProperty({}, Symbol.toStringTag, { value: 'x', writable: false }); var o = Object.create(p); o[Symbol.toStringTag] = 'z'; Object.prototype.hasOwnProperty.call(o, Symbol.toStringTag) ? 'own' : o[Symbol.toStringTag]"
        ),
        "x"
    );
}

#[test]
fn iterator_steps_read_done_and_value_through_getters() {
    assert_eq!(
        ok(
            "var iter = {}; iter[Symbol.iterator] = function () { return { next() { \
            return Object.defineProperty({}, 'value', { get() { throw new Error('v'); } }); } }; }; \
            var r; try { var [...x] = iter; r = 'no'; } catch (e) { r = e.message; } r"
        ),
        "v"
    );
}

#[test]
fn array_patterns_use_the_array_iterator_protocol() {
    assert_eq!(
        ok(
            "delete Array.prototype[Symbol.iterator]; var r; try { var [x] = [1]; r = 'no'; } catch (e) { r = e.constructor.name; } r"
        ),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var saved = Array.prototype[Symbol.iterator]; Array.prototype[Symbol.iterator] = function () { return { next() { return { done: true }; } }; }; var [a] = [1]; Array.prototype[Symbol.iterator] = saved; String(a)"
        ),
        "undefined"
    );
}

#[test]
fn regexp_indices_surrogates_and_flag_strings_at_the_script_level() {
    // The `d` flag adds `indices`: a [start, end] pair per group, and a
    // `groups` object for named groups.
    assert_eq!(ok("/(a)(?<n>b)?/d.exec('ab').indices[1].join()"), "0,1");
    assert_eq!(
        ok("String(/(a)(?<n>x)?/d.exec('a').indices[2])"),
        "undefined"
    );
    assert_eq!(ok("/(?<n>b)/d.exec('ab').indices.groups.n.join()"), "1,2");
    assert_eq!(ok("String(/a/.exec('a').indices)"), "undefined");
    assert_eq!(ok("/a/d.hasIndices + '/' + /a/.hasIndices"), "true/false");
    // The flags string lists d, g, i, m, s, u, v, y in that order.
    assert_eq!(ok("/a/d.flags + '/' + /a/gimsuy.flags"), "d/gimsuy");
    assert_eq!(ok("/a/v.flags"), "v");
    // Under u a pair is one character; without it, one code unit.
    assert_eq!(ok("'\\u{1F600}'.match(/./u)[0].length"), "2");
    assert_eq!(ok("'\\u{1F600}'.match(/./)[0].length"), "1");
    assert_eq!(ok("/\\udf06/u.test('\\ud834\\udf06')"), "false");
    assert_eq!(ok("/\\udf06/.test('\\ud834\\udf06')"), "true");
}

#[test]
fn regexp_flags_and_source_are_prototype_accessors_not_own_properties() {
    assert_eq!(
        ok("var r = /a/gi; [r.global, r.ignoreCase, r.multiline].join()"),
        "true,true,false"
    );
    assert_eq!(ok("/a/gimsuy.flags"), "gimsuy");
    assert_eq!(ok("/x\\/y/.source"), "x\\/y");
    assert_eq!(ok("Object.keys(/a/g).length"), "0");
    assert_eq!(ok("Object.getOwnPropertyNames(/a/).join()"), "lastIndex");
    assert_eq!(ok("'global' in /a/ ? 'yes' : 'no'"), "yes");
    assert_eq!(ok("String(RegExp.prototype.source)"), "(?:)");
    assert_eq!(ok("String(RegExp.prototype.global)"), "undefined");
    assert_eq!(ok("RegExp.prototype.flags === ''"), "true");
}

#[test]
fn regexp_flags_getter_reads_each_flag_through_get() {
    assert_eq!(
        ok("var r = /a/; Object.defineProperty(r, 'global', { get() { return true; } }); r.flags"),
        "g"
    );
}

#[test]
fn regexp_folds_simple_cases_and_allocates_from_new_target() {
    // CaseFolding (C and S): `\u{17f}` folds to `s` and `\u{b5}` to `\u{3bc}` under `iu`, while
    // dotless `\u{131}` and `\u{130}` fold to themselves.
    assert_eq!(
        ok(
            r#"String([/\u017F/iu.test("S"), /S/iu.test("\u017F"), /(\xB5)/ui.test("\u039C"), /i/iu.test("\u0131"), /\u0130/iu.test("i")])"#
        ),
        "true,true,true,false,false"
    );
    // CharacterSetMatcher: a single-character class member matches the input when
    // both fold to the same character, so `[K]` takes U+212A under `iu`.
    assert_eq!(
        ok(
            r#"String([/[\u212A]+/iu.exec("<k\u212A>")[0], /[K]+/iu.exec("<Kk\u212A>")[0].length])"#
        ),
        "k\u{212a},3"
    );
    // 22.2.4.1 step 7: RegExpAlloc reads newTarget.prototype before the flags
    // are converted, and a subclass instance keeps its own prototype.
    assert_eq!(
        ok(
            r#"var order = ""; var flags = { toString() { order += "s"; return "g"; } };
            var newTarget = Object.defineProperty(function () {}.bind(null), "prototype", {
                get() { order += "p"; return RegExp.prototype; }
            });
            Reflect.construct(RegExp, ["a", flags], newTarget);
            class Sub extends RegExp {}
            var sub = new Sub("a", "g");
            order + "," + (sub instanceof Sub) + "," + sub.test("a")"#
        ),
        "ps,true,true"
    );
    // 22.2.7.2 step 2: ToLength(lastIndex) runs before the flags are read, so a
    // recompilation inside its valueOf makes the match global.
    assert_eq!(
        ok(
            r#"var m = /a/; m.lastIndex = { valueOf() { m.compile("a", "g"); return 0; } };
            m[Symbol.match]("a"); String(m.lastIndex)"#
        ),
        "1"
    );
    // B.2.4.1: compile recompiles in place and resets lastIndex.
    assert_eq!(
        ok(r#"var r = /a/g; r.lastIndex = 4; r.compile("b", "i");
            [r.source, r.flags, r.lastIndex, r.test("B")].join(",")"#),
        "b,i,0,true"
    );
    // 22.2.6.17 step 2: a receiver that is not an Object throws before any read.
    assert_eq!(
        ok(r#"var threw = 0; for (var receiver of [undefined, 1, ""]) {
            try { RegExp.prototype.toString.call(receiver); } catch (error) { if (error instanceof TypeError) threw++; }
        } String(threw)"#),
        "3"
    );
    // 22.2.6.17: toString reads source and flags from any object.
    assert_eq!(
        ok(r#"RegExp.prototype.toString.call({ source: "a", flags: "gi" })"#),
        "/a/gi"
    );
}

#[test]
fn super_references_and_object_literal_methods_follow_the_spec() {
    // 13.5.1.2: deleting a super reference throws a ReferenceError. 6.2.5.5 PutValue:
    // a read-only inherited property refuses the write, which throws in strict code
    // and is silent in sloppy code. 15.4.4: an object-literal method is not a
    // constructor and has no `prototype`, but a generator method keeps one.
    assert_eq!(
        ok(r#"
            Object.defineProperty(Object.prototype, "prop", { value: 1, writable: false });
            class B {}
            class A extends B {
                deleted() { try { delete super.x; return "no"; } catch (error) { return error instanceof ReferenceError; } }
                written() { try { super.prop = 2; return "no"; } catch (error) { return error instanceof TypeError; } }
            }
            var sloppy = { write() { super.prop = 3; return "quiet"; } };
            [new A().deleted(), new A().written(), sloppy.write(),
             ({ m() {} }).m.hasOwnProperty("prototype"), ({ *g() {} }).g.hasOwnProperty("prototype")].join(",")
        "#),
        "true,true,quiet,false,true"
    );
}

#[test]
fn object_prototype_methods_coerce_a_nullish_this_before_their_argument_work() {
    // 20.1.3.3 isPrototypeOf: an object V reaches ToObject(this), which throws for
    // null or undefined, but a primitive V returns false first. 20.1.3.5
    // toLocaleString invokes `toString` on `this`, which throws for a nullish `this`.
    assert_eq!(
        ok(r#"var log = [];
            var proto = Object.prototype.isPrototypeOf;
            try { proto.call(null, {}); log.push("no"); } catch (error) { log.push(error instanceof TypeError); }
            try { proto.call(undefined, 1); log.push(String(proto.call(null, 1))); } catch (error) { log.push("bad"); }
            try { Object.prototype.toLocaleString.call(null); log.push("no"); } catch (error) { log.push(error instanceof TypeError); }
            log.join(",")"#),
        "true,false,true"
    );
}

#[test]
fn built_in_species_getters_are_named_get_species() {
    // 23.1.2.5 get Array [ @@species ]: the accessor's name is "get [Symbol.species]".
    assert_eq!(
        ok("Object.getOwnPropertyDescriptor(Array, Symbol.species).get.name"),
        "get [Symbol.species]"
    );
}

#[test]
fn get_own_property_symbols_reads_a_proxy_through_its_own_keys() {
    // 20.1.2.11 steps 1-2: GetOwnPropertyKeys(O, symbol) takes [[OwnPropertyKeys]],
    // which a proxy without an ownKeys trap answers from its target.
    assert_eq!(
        ok(r#"var target = {}; var s = Symbol("t");
            Object.defineProperty(target, s, { value: 1 });
            Object.defineProperty(target, Symbol.iterator, { value: 2 });
            var keys = Object.getOwnPropertySymbols(new Proxy(target, {}));
            [keys.length, keys.includes(s), keys.includes(Symbol.iterator)].join(",")"#),
        "2,true,true"
    );
}

#[test]
fn object_literal_accessors_are_named_with_their_get_or_set_prefix() {
    // ECMA-262 15.4.5 (SetFunctionName with a prefix): an accessor's function is
    // named `get ` or `set ` before its key, for identifier, numeric and symbol keys.
    assert_eq!(
        ok(
            r#"var s = Symbol("q"); var o = { get a() {}, set a(v) {}, get 123() {}, get [s]() {} };
            var a = Object.getOwnPropertyDescriptor(o, "a");
            [a.get.name, a.set.name, Object.getOwnPropertyDescriptor(o, "123").get.name,
             Object.getOwnPropertyDescriptor(o, s).get.name].join(",")"#
        ),
        "get a,set a,get 123,get [q]"
    );
}

#[test]
fn a_unicode_back_reference_matches_whole_code_points() {
    assert_eq!(
        ok(r#"String(/foo(.+)bar\1/u.exec("foo\uD834bar\uD834\uDC00"))"#),
        "null"
    );
    assert_eq!(
        ok(r#"String(/foo(.+)bar\1/u.exec("foo\uD834bar\uD834"))"#),
        "foo\u{fffd}bar\u{fffd},\u{fffd}"
    );
    assert_eq!(
        ok(r#"String(/^(.+)\1$/u.exec("\uDC00foobar\uD834\uDC00foobar\uD834"))"#),
        "null"
    );
}

#[test]
fn property_is_enumerable_reads_symbol_keyed_own_properties() {
    // \u00A720.1.3.4: the key goes through ToPropertyKey, so a symbol key finds
    // its own property the same way a string key does.
    assert_eq!(
        ok("var s = Symbol(); var o = {}; o[s] = 1; o.propertyIsEnumerable(s)"),
        "true"
    );
    assert_eq!(
        ok(
            "var s = Symbol(); var o = {}; Object.defineProperty(o, s, { value: 1 }); o.propertyIsEnumerable(s)"
        ),
        "false"
    );
    assert_eq!(
        ok("var s = Symbol(); var o = {}; o.propertyIsEnumerable(s)"),
        "false"
    );
    assert_eq!(
        ok(
            "var s = Symbol(); var o = {}; o[s] = 1; Object.prototype.propertyIsEnumerable.call(o, s)"
        ),
        "true"
    );
    assert_eq!(ok("var o = { a: 1 }; o.propertyIsEnumerable('a')"), "true");
}

#[test]
fn cover_initialized_names_are_patterns_only() {
    // §13.2.5.1 CoverInitializedName: `{ name = value }` is an AssignmentPattern
    // once the literal is the target of `=` or a for-in/of head.
    assert_eq!(ok("var x; ({ x = 1 } = {}); x"), "1");
    assert_eq!(ok("var x; ({ x = 2 } = { x: 5 }); x"), "5");
    assert_eq!(ok("var a; [{ a = 3 }] = [{}]; a"), "3");
    assert_eq!(ok("var n; for ({ n = 4 } of [{}]) ; n"), "4");
    assert_eq!(ok("var b; ({ p: { b = 2 } } = { p: {} }); b"), "2");
    assert_eq!(ok("var f; ({ f = function () {} } = {}); f.name"), "f");
    assert_eq!(ok("var z; (({ z = 9 } = {})); z"), "9");
    assert_eq!(ok("(({ x = 7 }) => x)({})"), "7");
    // A `=` nested inside a pattern position resolves its own members.
    assert_eq!(
        ok("var p, q; [{ p = 1 }, { q = 2 }] = [{}, {}]; p + ':' + q"),
        "1:2"
    );
    assert_eq!(ok("var r; [{ r = 5 } = {}] = []; r"), "5");
    for source in [
        "({ x = 1 })",
        "var o = { x = 1 };",
        "function f() {} f({ x = 1 });",
        "var a = [{ x = 1 }];",
        "var a; [{ a = 1 }.a] = [];",
        "var a; ({ a = 1 }).a = 2;",
        "var a; ({ a = 1 }) += 1;",
        "var a; [{ a = 1 } += 1] = [];",
        "for ({ x = 1 }; false;) ;",
        "var a = true ? { x = 1 } : 2;",
        "var a; [a = { x = 1 }] = [];",
        "var a; ({ a = 1 } &&= 2);",
        "'use strict'; var r; ({ eval = 1 } = {});",
        "var o; ({ ...{ x = 1 } } = {});",
        "var r; ({ if = 1 } = {});",
    ] {
        assert_eq!(
            eval(source).unwrap_err().kind(),
            JsErrorKind::Syntax,
            "{source}"
        );
    }
}

#[test]
fn for_in_destructuring_assigns_each_key_to_the_pattern() {
    // §14.7.5.6: a for-in head may bind or assign a pattern from each key.
    assert_eq!(ok("var a; for (var [a] in { xy: 1 }) ; a"), "x");
    assert_eq!(ok("var z; for (var { 0: z } in { ab: 1 }) ; z"), "a");
    assert_eq!(ok("var w; for ([w] in { ab: 1 }) ; w"), "a");
    assert_eq!(ok("var v; for ({ 0: v } in { ab: 1 }) ; v"), "a");
    assert_eq!(
        ok(
            "var fs = []; for (let [k] in { ab: 1, cd: 1 }) fs.push(function () { return k; }); fs[0]() + fs[1]()"
        ),
        "ac"
    );
    assert_eq!(ok("var t; for (t in { p: 1 }) ; t"), "p");
    assert_eq!(ok("var o = {}; for (o.k in { q: 1 }) ; o.k"), "q");
    // `var` may repeat a name, but a lexical head may not (ECMA-262 14.7.5.1).
    assert_eq!(ok("var x, y; for (var [x, y] in { ab: 1 }) ; x + y"), "ab");
    for source in [
        "for (let [x, x] in {}) {}",
        "for (const [x, x] of []) {}",
        "for (let { a: x, b: x } of []) {}",
    ] {
        assert_eq!(
            eval(source).unwrap_err().kind(),
            JsErrorKind::Syntax,
            "{source}"
        );
    }
}

#[test]
fn private_methods_are_own_elements_installed_on_each_instance() {
    // §7.3.31 PrivateMethodOrAccessorAdd and §7.3.32 PrivateElementFind: a
    // private method is the instance's own element, so a prototype or a
    // subclass cannot supply it, and a second initialization is a TypeError.
    assert_eq!(
        ok(
            "class C { #m() { return 7; } get #g() { return 3; } t() { return this.#m() + this.#g; } } new C().t()"
        ),
        "10"
    );
    assert_eq!(
        ok(
            "class C { #m() { return 7; } static r(o) { return o.#m(); } } var r; try { C.r(Object.create(C.prototype)); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
    assert_eq!(
        ok(
            "class C { static #s() { return 1; } static s() { return this.#s(); } } class D extends C {} var r; try { D.s(); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
    assert_eq!(
        ok(
            "class C { #m() {} static has(o) { return #m in o; } } C.has(new C()) + ':' + C.has({})"
        ),
        "true:false"
    );
    assert_eq!(
        ok(
            "class Base { constructor(o) { return o; } } class C extends Base { #m() {} } var obj = {}; new C(obj); var r; try { new C(obj); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
    assert_eq!(
        ok(
            "class A { constructor(arg) { return arg; } } class C extends A { #x; constructor(arg) { super(arg); } } var holder = new C(); var r; try { new C(holder); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn switch_selects_the_matching_clause_before_falling_back_to_default() {
    // §14.12.4 CaseBlockEvaluation: every case is tested before `default` is
    // used, so a `default` that comes first does not run when a later case matches.
    assert_eq!(
        ok("var r = ''; switch (2) { default: r += 'd'; case 2: r += 'b'; } r"),
        "b"
    );
    assert_eq!(
        ok("var r = ''; switch (9) { default: r += 'd'; case 2: r += 'b'; } r"),
        "db"
    );
    assert_eq!(
        ok("var r = ''; switch (1) { case 0: r += 'a'; default: r += 'd'; case 1: r += 'b'; } r"),
        "b"
    );
    assert_eq!(
        ok("var r = ''; switch (7) { case 0: r += 'a'; default: r += 'd'; case 1: r += 'b'; } r"),
        "db"
    );
    assert_eq!(
        ok("var r = 'none'; switch (5) { case 1: r = 'one'; } r"),
        "none"
    );
}

#[test]
fn switch_case_block_is_one_lexical_scope_with_hoisted_functions() {
    // §14.12.4 step 2: the case block's declarations are instantiated before any
    // clause runs, and they are scoped to the switch.
    assert_eq!(
        ok("var r; switch (1) { case 1: function f() { return 5; } r = f(); } r"),
        "5"
    );
    assert_eq!(
        ok("var r; switch (0) { default: function g() { return 6; } r = g(); } r"),
        "6"
    );
    assert_eq!(
        ok("switch (1) { case 1: let a = 4; } typeof a"),
        "undefined"
    );
    assert_eq!(
        ok("var r = 'ok'; switch (0) { case 1: function f() {} default: function f() {} } r"),
        "ok"
    );
}

#[test]
fn completion_values_flow_through_switch_clauses_and_break_or_continue() {
    // ECMA-262 14.12.4 CaseBlockEvaluation with UpdateEmpty: an empty clause keeps the
    // value, and a break or continue carries the value its statement list reached.
    assert_eq!(
        ok("1; switch ('a') { case 'a': break; default: }"),
        "undefined"
    );
    assert_eq!(
        ok("2; switch ('a') { case 'a': { 3; break; } default: }"),
        "3"
    );
    assert_eq!(ok("6; switch ('a') { case 'a': 7; default: }"), "7");
    assert_eq!(
        ok("9; switch ('a') { default: case 'b': 10; case 'c': 11; }"),
        "11"
    );
    assert_eq!(
        ok("4; do { switch ('a') { case 'a': continue; default: } } while (false)"),
        "undefined"
    );
    assert_eq!(
        ok("5; do { switch ('a') { case 'a': { 6; continue; } default: } } while (false)"),
        "6"
    );
    // Loops and labels take the value of a break the same way.
    assert_eq!(ok("1; while (true) { 3; break; }"), "3");
    assert_eq!(ok("1; l: { 7; break l; }"), "7");
    assert_eq!(ok("1; while (true) { if (true) break; }"), "undefined");
}

#[test]
fn block_function_in_sloppy_script_gets_a_global_var_copied_on_evaluation() {
    // Annex B.3.2.2: the global var exists from instantiation, holding undefined,
    // and evaluating the declaration copies the block binding to it.
    assert_eq!(
        ok("var a = typeof f; { function f() { return 1; } } a + ',' + typeof f"),
        "undefined,function"
    );
    // CreateGlobalVarBinding(F, false): a non-configurable, enumerable global.
    assert_eq!(
        ok(
            "{ function g() {} } var d = Object.getOwnPropertyDescriptor(globalThis, 'g'); \
            [d.configurable, d.writable, d.enumerable].join()"
        ),
        "false,true,true"
    );
    // The block binding is a mutable binding of its own (BlockDeclarationInstantiation).
    assert_eq!(
        ok("var r; { function h() { h = 2; return 1; } r = h(); } r + ',' + typeof h"),
        "1,function"
    );
}

#[test]
fn block_function_in_sloppy_function_gets_a_var_binding_of_the_function() {
    assert_eq!(
        ok("function h() { var a = typeof f; { function f() {} } return a + ',' + typeof f; } h()"),
        "undefined,function"
    );
    // A block-level function named like a parameter keeps the parameter (B.3.2.1 step 1.b).
    assert_eq!(
        ok("function p(f) { { function f() {} } return typeof f; } p(3)"),
        "number"
    );
    // A `let` of the same name in the body makes the var an early error, so the
    // block function stays in its block.
    assert_eq!(
        ok("function q() { let f = 2; { function f() {} } return f; } q()"),
        "2"
    );
    // The arguments object is not replaced by a block-level function named `arguments`.
    assert_eq!(
        ok(
            "function ar() { { function arguments() {} } return Object.prototype.toString.call(arguments); } ar()"
        ),
        "[object Arguments]"
    );
    // Strict code declares block functions lexically only.
    assert_eq!(
        ok("function st() { 'use strict'; { function s() {} } return typeof s; } st()"),
        "undefined"
    );
    // A destructuring parameter's name counts as a parameter name.
    assert_eq!(
        ok("function dp([f]) { { function f() {} } return typeof f; } dp([4])"),
        "number"
    );
}

#[test]
fn object_literal_values_name_anonymous_functions_after_their_key() {
    // §13.2.5.5 step 7: `key: AssignmentExpression` names an anonymous function,
    // arrow or class after the key; a symbol key gives `[description]`.
    assert_eq!(
        ok(
            "var o = { id: () => {}, f: function () {}, c: class {} }; [o.id.name, o.f.name, o.c.name].join()"
        ),
        "id,f,c"
    );
    assert_eq!(
        ok(
            "var s = Symbol('d'); var t = Symbol(); var o = { [s]: () => {}, [t]: function () {} }; o[s].name + '|' + o[t].name"
        ),
        "[d]|"
    );
    // A named function keeps its own name.
    assert_eq!(ok("({ g: function h() {} }).g.name"), "h");
}

#[test]
fn object_literal_methods_read_super_from_their_home_object() {
    // §13.2.5.4 and §15.4.4: a method's [[HomeObject]] is its object literal, so
    // `super.name` reads the prototype of that object, and a method is not a constructor.
    assert_eq!(
        ok(
            "var proto = { m() { return 'p'; } }; var o = { __proto__: proto, m() { return super.m() + 'o'; } }; o.m()"
        ),
        "po"
    );
    assert_eq!(
        ok("var o = { m() { return super.x; } }; Object.setPrototypeOf(o, { x: 5 }); o.m()"),
        "5"
    );
    assert_eq!(
        ok(
            "var base = { get v() { return 2; } }; var o = { __proto__: base, get v() { return super.v * 10; } }; o.v"
        ),
        "20"
    );
    assert_eq!(
        ok("var p = { x: 3 }; var o = { __proto__: p, m() { return (() => super.x)(); } }; o.m()"),
        "3"
    );
    assert_eq!(
        ok("var o = { __proto__: {}, m() { super.y = 4; return this.y; } }; o.m()"),
        "4"
    );
    assert_eq!(
        ok("var r; try { new ({ m() {} }).m(); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
}

#[test]
fn labels_refuse_strict_reserved_words_and_labelled_functions_are_sloppy_only() {
    // §13.1.1 and §14.13.1: a label is a LabelIdentifier, and Annex B.3.2 allows a
    // labelled plain function only where the code is sloppy.
    assert_eq!(ok("l: function f() {} 'ok'"), "ok");
    assert_eq!(ok("yield: 1; 'ok'"), "ok");
    for source in [
        "'use strict'; l: function f() {}",
        "'use strict'; yield: 1;",
        "'use strict'; let: 1;",
    ] {
        assert_eq!(
            eval(source).unwrap_err().kind(),
            JsErrorKind::Syntax,
            "{source}"
        );
    }
}

#[test]
fn an_escaped_contextual_keyword_is_an_identifier_not_a_modifier() {
    // §12.7.2: an identifier spelled with escapes is never the keyword it spells,
    // so `get`, `async` and `new.target` are early errors where the keyword is required.
    for source in [
        "({ \\u0067et x() {} })",
        "({ \\u0061sync m() {} })",
        "class C { st\\u0061tic m() {} }",
        "function f() { return new.\\u0074arget; }",
        "\\u0061sync function f() {}",
    ] {
        assert_eq!(
            eval(source).unwrap_err().kind(),
            JsErrorKind::Syntax,
            "{source}"
        );
    }
}

#[test]
fn a_slash_after_a_private_name_is_division() {
    // §12.5: a private name is an operand, so `/` after it is not a regex.
    assert_eq!(
        ok("class C { #f = 4; m() { return this.#f /= 2; } } new C().m()"),
        "2"
    );
    assert_eq!(
        ok("class C { #f = 4; m() { return this.#f / 2; } } new C().m()"),
        "2"
    );
}

#[test]
fn array_assignment_pattern_takes_only_what_it_needs_and_closes_the_iterator() {
    // §13.15.5.5: the pattern steps the iterator per element, and an early
    // finish calls `return()`, which must produce an object.
    assert_eq!(
        ok("var r; try { [] = 1; } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var x; var it = { [Symbol.iterator]() { return { next() { return { value: 1, done: false }; }, return() { return null; } }; } }; var r; try { [x] = it; } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var q; var it = { [Symbol.iterator]() { return { next() { return { value: 1, done: false }; }, return() { throw new RangeError('stop'); } }; } }; var r; try { [q] = it; } catch (e) { r = e.name; } r"
        ),
        "RangeError"
    );
    assert_eq!(
        ok(
            "var n = 0; var a; var it = { [Symbol.iterator]() { return { next() { n++; return { value: n, done: false }; }, return() { return {}; } }; } }; [a] = it; a + ':' + n"
        ),
        "1:1"
    );
    assert_eq!(
        ok("function* g() { var i = 0; while (true) yield i++; } var b, c; [b, c] = g(); b + c"),
        "1"
    );
    assert_eq!(ok("var r; [...r] = [1, 2, 3]; r.join()"), "1,2,3");
    // A `next()` that throws leaves the iterator done, so it is not closed.
    assert_eq!(
        ok(
            "var n = 0, c = 0; var it = { [Symbol.iterator]() { return { next() { n++; throw new RangeError('x'); }, return() { c++; return {}; } }; } }; var a; try { [a] = it; } catch (e) {} n + ':' + c"
        ),
        "1:0"
    );
    assert_eq!(
        ok("var a, b; [, a, , b] = [1, 2, 3, 4]; a + ':' + b"),
        "2:4"
    );
}

#[test]
fn object_keys_convert_with_to_property_key() {
    // §7.1.19 ToPropertyKey: an object key runs ToPrimitive (string hint)
    // first, so a Symbol wrapper addresses the symbol it wraps everywhere a
    // key is taken: member read and write, `in`, literals and `hasOwnProperty`.
    assert_eq!(
        ok(
            "var s = Object(Symbol()); var obj = {}; obj[s] = 'ok'; [s in obj, obj.hasOwnProperty(s), obj[s], Object.getOwnPropertySymbols(obj).length].join()"
        ),
        "true,true,ok,1"
    );
    assert_eq!(
        ok(
            "var u = Symbol(); var s = Object(u); var obj = {[s]: 1}; [Object.getOwnPropertySymbols(obj)[0] === u, obj[u], u in obj].join()"
        ),
        "true,1,true"
    );
    assert_eq!(
        ok(
            "var k = { toString() { return 'named'; } }; var obj = {}; obj[k] = 1; Object.keys(obj).join()"
        ),
        "named"
    );
}

#[test]
fn computed_keys_convert_after_the_base_check_and_the_value() {
    // A null base throws before its key converts (GetValue and PutValue coerce
    // the base first), and a plain assignment converts its key in PutValue,
    // after the value expression runs.
    assert_eq!(
        ok(
            "var r = []; var k = { toString() { r.push('key'); return 'k'; } }; try { null[k] += (r.push('rhs'), 1); } catch (e) { r.push(e.name); } r.join()"
        ),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var log = []; var base = {}; var k = { toString() { log.push('key'); return 'k'; } }; base[k] = (log.push('rhs'), 1); log.join()"
        ),
        "rhs,key"
    );
}

#[test]
fn destructuring_targets_resolve_their_reference_before_the_iterator_steps() {
    // §13.15.5.5 AssignmentElement and AssignmentRestElement: a simple target's
    // reference (base and key) is evaluated before the iterator steps, and its key
    // converts only when the value is written, after the step.
    assert_eq!(
        ok(
            "var log = []; var it = { next() { log.push('step'); return { done: true }; } }; var src = {}; src[Symbol.iterator] = () => it; var t = { set q(v) { log.push('set'); } }; ([t[{ toString() { log.push('key'); return 'q'; } }]] = src); log.join()"
        ),
        "step,key,set"
    );
    assert_eq!(
        ok(
            "var log = []; var it = { next() { log.push('step'); return { done: true }; } }; var src = {}; src[Symbol.iterator] = () => it; var t = { set q(v) { log.push('set'); } }; ([...t[{ toString() { log.push('key'); return 'q'; } }]] = src); log.join()"
        ),
        "step,key,set"
    );
    // A throwing target reference closes the iterator without stepping it.
    assert_eq!(
        ok(
            "var closed = 0; var stepped = 0; var it = { [Symbol.iterator]() { return { next() { stepped++; return { done: false, value: 1 }; }, return() { closed++; return {}; } }; } }; var r; try { [{}[(() => { throw new RangeError('t'); })()]] = it; } catch (e) { r = e.name + closed + stepped; } r"
        ),
        "RangeError10"
    );
    // A null base throws in PutValue, after the value expression has run.
    assert_eq!(
        ok(
            "var n = 0; var base = null; var r; try { base.prop = n += 1; } catch (e) { r = e.name + n; } r"
        ),
        "TypeError1"
    );
    // A compound assignment converts its key once, in GetValue.
    assert_eq!(
        ok("var c = 0; var a = [1]; a[{ toString() { c++; return '0'; } }] += 1; a[0] + ',' + c"),
        "2,1"
    );
}

#[test]
fn for_of_heads_bind_their_loop_name_in_tdz_and_need_an_iterator() {
    // ECMA-262 14.7.5.6 ForIn/OfHeadEvaluation: a lexical loop name is uninitialized
    // while the iterable expression runs.
    assert_eq!(
        thrown_name("{ let x = 1; for (let x of [x]) {} }"),
        "ReferenceError"
    );
    // GetIterator on a value with no @@iterator method is a TypeError.
    assert_eq!(thrown_name("for (var y of {}) {}"), "TypeError");
    assert_eq!(thrown_name("for (var n of 0) {}"), "TypeError");
    // IteratorClose on break: a `return` result that is not an object is a TypeError.
    assert_eq!(
        thrown_name(
            "var it = { next() { return { done: false, value: 1 }; }, return() { return 0; } }; var o = {}; o[Symbol.iterator] = () => it; for (var q of o) break;"
        ),
        "TypeError"
    );
}

#[test]
fn object_literal_members_name_computed_methods_and_replace_accessors() {
    // SetFunctionName (ECMA-262 15.4.4): a computed method takes its key's name.
    assert_eq!(
        ok("var s = Symbol('test262'); var o = { [s]() {} }; o[s].name"),
        "[test262]"
    );
    // CreateDataPropertyOrThrow replaces the accessor the literal defined earlier.
    assert_eq!(
        ok("var o = { get foo() { return 1; }, foo: 2 }; o.foo"),
        "2"
    );
}

#[test]
fn a_yield_in_a_computed_object_key_suspends_the_generator() {
    // The key is computed in source order, so the suspended key is the one the
    // generator resumes with.
    assert_eq!(
        ok(
            "function* g() { var o = { [yield 'k']: 1 }; return Object.keys(o)[0]; } var it = g(); it.next(); it.next('kk').value"
        ),
        "kk"
    );
}

#[test]
fn unicode_property_space_is_the_white_space_alias() {
    // ECMA-262 Table 67: `\p{space}` names the White_Space property.
    assert_eq!(
        ok(
            "[/^\\p{space}+$/u.test(' \\t\\u00a0\\u3000\\u2028'), /\\p{space}/u.test('a'), /\\P{space}/u.test('a')].join()"
        ),
        "true,false,true"
    );
}

#[test]
fn array_buffer_is_view_getter_names_and_buffer_constructors() {
    // §25.1.5.1: `isView` is true for typed arrays and DataViews by slot; the
    // getters are named `get <property>`; buffer hosts are constructors.
    assert_eq!(
        ok(
            "[ArrayBuffer.isView(new Uint8Array(1)), ArrayBuffer.isView(new DataView(new ArrayBuffer(1))), ArrayBuffer.isView([]), ArrayBuffer.isView(), ArrayBuffer.isView.length, ArrayBuffer.isView.name].join()"
        ),
        "true,true,false,false,1,isView"
    );
    assert_eq!(
        ok(
            "var d = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength'); d.get.name"
        ),
        "get byteLength"
    );
    assert_eq!(
        ok(
            "class Sized extends ArrayBuffer {}; [new Sized(3).byteLength, Reflect.construct(ArrayBuffer, [5]).byteLength, Reflect.construct(DataView, [new ArrayBuffer(2)]).byteLength].join()"
        ),
        "3,5,2"
    );
}

#[test]
fn data_view_bigint_accessors_read_and_write_both_byte_orders() {
    // ECMA-262 25.2.1.5 and 25.2.1.6: the eight bytes hold the value modulo
    // 2^64, big-endian unless the accessor is asked for little-endian.
    assert_eq!(
        ok(
            "var v = new DataView(new ArrayBuffer(16)); v.setBigInt64(0, -2n); v.setBigUint64(8, (2n ** 64n) - 1n); [v.getBigInt64(0), v.getBigUint64(8), v.getBigUint64(0), v.getBigInt64(8, true), v.getUint8(7)].join()"
        ),
        "-2,18446744073709551615,18446744073709551614,-1,254"
    );
    assert_eq!(
        ok(
            "var v = new DataView(new ArrayBuffer(8)); var r; try { v.setBigInt64(0, 1); } catch (e) { r = e.name; } [r, DataView.prototype.getBigInt64.length, DataView.prototype.setBigInt64.length].join()"
        ),
        "TypeError,1,2"
    );
}

#[test]
fn bigint_typed_arrays_store_and_read_bigints() {
    // ECMA-262 23.2 and 10.4.5.11: BigInt64Array and BigUint64Array elements
    // are BigInts, stored modulo 2^64.
    assert_eq!(
        ok(
            "var a = new BigInt64Array(2); a[0] = -5n; a[1] = 2n ** 63n; [a[0], a[1], a.length, a.byteLength, BigInt64Array.BYTES_PER_ELEMENT, Object.prototype.toString.call(a)].join()"
        ),
        "-5,-9223372036854775808,2,16,8,[object BigInt64Array]"
    );
    assert_eq!(
        ok(
            "var b = new BigUint64Array([1n, (2n ** 64n) - 1n]); var c = BigInt64Array.from([3n, -1n]); var d = BigInt64Array.of(7n); [b[0], b[1], typeof b[0], c[1], d[0]].join()"
        ),
        "1,18446744073709551615,bigint,-1,7"
    );
    assert_eq!(
        ok("[Int8Array.from('ab').join(), Int8Array.from([1, 2], (x) => x * 3).join()].join()"),
        "0,0,3,6"
    );
}

#[test]
fn bigint_typed_array_methods_work_on_bigints() {
    // The element methods read and write BigInts, and compare and sort them as
    // BigInts (ECMA-262 23.2.3).
    assert_eq!(
        ok(
            "var a = new BigInt64Array([3n, -1n, 2n]); [a.indexOf(2n), a.includes(-1n), a.indexOf(2), a.join('|'), a.at(-1), a.slice(1).join(), a.map((x) => x * 2n).join(), a.filter((x) => x > 0n).join(), a.reduce((s, x) => s + x, 0n), a.sort().join(), a.toSorted().join(), a.with(0, 9n)[0], a.reverse().join()].join(';')"
        ),
        "2;true;-1;3|-1|2;2;-1,2;6,-2,4;3,2;4;-1,2,3;-1,2,3;9;3,2,-1"
    );
}

#[test]
fn array_define_own_property_grows_and_shrinks_length() {
    // §10.4.2.1: an index at or past the length grows it; §10.4.2.4
    // `ArraySetLength` deletes the top indices and stops at the first one that
    // refuses, leaving `length` one past it and reporting failure.
    assert_eq!(
        ok(
            "var a = []; Object.defineProperty(a, '5', { value: 1, writable: true, enumerable: true, configurable: true }); a.length"
        ),
        "6"
    );
    assert_eq!(
        ok(
            "var a = [0, 1, 2]; Object.defineProperty(a, 'length', { value: 1 }); a.length + ':' + a.join()"
        ),
        "1:0"
    );
    assert_eq!(
        ok(
            "var a = [0, 1, 2]; Object.defineProperty(a, '1', { configurable: false }); var r; try { Object.defineProperty(a, 'length', { value: 0 }); } catch (e) { r = e.name; } [r, a.length, a.hasOwnProperty('0')].join()"
        ),
        "TypeError,2,true"
    );
    // A non-writable length refuses an index at or past it.
    assert_eq!(
        ok(
            "var a = []; Object.defineProperty(a, 'length', { writable: false }); var r; try { Object.defineProperty(a, '0', { value: 1, writable: true, enumerable: true, configurable: true }); } catch (e) { r = e.name; } [r, a.length, a.hasOwnProperty('0')].join()"
        ),
        "TypeError,0,false"
    );
    // §10.4.2.4 step 3: a length that is not a uint32 is a RangeError.
    assert_eq!(
        ok(
            "var r; try { Object.defineProperty([], 'length', { value: -1 }); } catch (e) { r = e.name; } r"
        ),
        "RangeError"
    );
    // §10.4.2.4 step 16: `writable: false` in the same define takes effect last.
    assert_eq!(
        ok(
            "var a = [1, 2, 3]; Object.defineProperty(a, 'length', { value: 1, writable: false }); var r; try { a.push(9); } catch (e) { r = e.name; } [a.length, a.join(), Object.getOwnPropertyDescriptor(a, 'length').writable, r].join()"
        ),
        "1,1,false,TypeError"
    );
}

#[test]
fn object_assign_reads_getters_copies_symbols_and_throws_on_refused_writes() {
    // §20.1.2.1: [[Get]] on each enumerable own key (strings, then symbols),
    // then a throwing [[Set]] on the target.
    assert_eq!(ok("Object.assign({}, { get a() { return 1; } }).a"), "1");
    assert_eq!(
        ok("var s = Symbol('x'); var src = {}; src[s] = 2; Object.assign({}, src)[s]"),
        "2"
    );
    assert_eq!(ok("Object.assign([], { 2: 'x' }).length"), "3");
    assert_eq!(
        ok(
            "var r = []; try { Object.assign(Object.freeze({ a: 1 }), { a: 2 }); } catch (e) { r.push(e.name); } try { Object.assign(null); } catch (e) { r.push(e.name); } r.join()"
        ),
        "TypeError,TypeError"
    );
    assert_eq!(
        ok(
            "var calls = []; var s = { get a() { calls.push('get a'); return 1; }, b: 2 }; Object.assign({}, s); calls.join()"
        ),
        "get a"
    );
}

#[test]
fn enumerable_own_property_helpers_use_get_and_throw_on_nullish() {
    // §7.3.22 EnumerableOwnProperties: `values` and `entries` read through [[Get]].
    assert_eq!(ok("Object.values({ get a() { return 7; } }).join()"), "7");
    assert_eq!(
        ok("Object.entries({ get a() { return 7; } })[0].join()"),
        "a,7"
    );
    assert_eq!(
        ok("var r; try { Object.keys(undefined); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
}

#[test]
fn integrity_builtins_pass_non_objects_through() {
    // §20.1.2.5, 20.1.2.6, 20.1.2.13, 20.1.2.14, 20.1.2.15, 20.1.2.16 (ECMA-262).
    assert_eq!(
        ok(
            "[Object.isFrozen(1), Object.isSealed('s'), Object.isExtensible(1), Object.seal('s'), Object.freeze(true), Object.preventExtensions(null), Object.freeze(undefined) === undefined].join()"
        ),
        "true,true,false,s,true,,true"
    );
    // A string wrapper's virtual slots are already frozen-compatible.
    assert_eq!(
        ok("var s = Object.freeze(new String('ab')); [Object.isFrozen(s), s[0]].join()"),
        "true,a"
    );
}

#[test]
fn object_to_string_tags_follow_builtin_and_symbol_to_string_tag() {
    // §20.1.3.6: a string-valued @@toStringTag wins, a non-string one is
    // ignored, and a function or array proxy tags as its target does.
    assert_eq!(
        ok(
            "var t = Object.prototype.toString; [t.call(new Map()), t.call(new Set()), t.call(Symbol('d')), t.call(1n)].join()"
        ),
        "[object Map],[object Set],[object Symbol],[object BigInt]"
    );
    assert_eq!(
        ok(
            "var t = Object.prototype.toString; delete Set.prototype[Symbol.toStringTag]; var r = t.call(new Set()); Object.defineProperty(Math, Symbol.toStringTag, { value: Symbol() }); r + t.call(Math)"
        ),
        "[object Object][object Object]"
    );
    assert_eq!(
        ok(
            "var t = Object.prototype.toString; [t.call(new Proxy(function () {}, {})), t.call(new Proxy([], {}))].join()"
        ),
        "[object Function],[object Array]"
    );
    assert_eq!(
        ok(
            "var r; try { Object.prototype.toString.call(Object.defineProperty({}, Symbol.toStringTag, { get() { throw new RangeError('tag'); } })); } catch (e) { r = e.name; } r"
        ),
        "RangeError"
    );
    // §20.1.3.5: `Object.prototype.toLocaleString` is `Invoke(this, "toString")`.
    assert_eq!(
        ok(
            "({ toString() { return 'T'; } }).toLocaleString() + ':' + Object.prototype.toLocaleString.call(5)"
        ),
        "T:5"
    );
}

#[test]
fn annex_b_accessor_helpers_walk_the_chain_and_check_their_arguments() {
    // B.2.2.4: `__lookupGetter__` reads the first own-or-inherited descriptor.
    assert_eq!(
        ok(
            "var p = { get x() { return 1; } }; var o = Object.create(p); [typeof o.__lookupGetter__('x'), o.__lookupGetter__('x') === Object.getOwnPropertyDescriptor(p, 'x').get, o.__lookupSetter__('x')].join()"
        ),
        "function,true,"
    );
    // B.2.2.2: a non-callable getter is a TypeError.
    assert_eq!(
        ok("var r; try { ({}).__defineGetter__('x', 1); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
    assert_eq!(
        ok("var o = {}; o.__defineSetter__('y', function (v) { this.z = v; }); o.y = 4; o.z"),
        "4"
    );
}

#[test]
fn object_get_prototype_of_and_is_prototype_of_use_the_proxy_trap() {
    // §10.5.1 [[GetPrototypeOf]] runs the handler's trap.
    assert_eq!(
        ok(
            "Object.getPrototypeOf(new Proxy({}, { getPrototypeOf() { return Array.prototype; } })) === Array.prototype"
        ),
        "true"
    );
    assert_eq!(
        ok("Array.prototype.isPrototypeOf(new Proxy([], {}))"),
        "true"
    );
}

#[test]
fn proto_setter_and_entry_builders_follow_the_spec_on_edge_inputs() {
    // B.2.2.1.2: `RequireObjectCoercible(this)` runs before the argument.
    assert_eq!(
        ok(
            "var set = Object.getOwnPropertyDescriptor(Object.prototype, '__proto__').set; var r; try { set.call(null, {}); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
    // §20.1.2.7 `Object.fromEntries` uses CreateDataPropertyOrThrow, so an
    // inherited setter does not run.
    assert_eq!(
        ok(
            "Object.defineProperty(Object.prototype, 'fe_probe', { set() { throw new Error('setter ran'); }, configurable: true }); var v = Object.fromEntries([['fe_probe', 1]]).fe_probe; delete Object.prototype.fe_probe; v"
        ),
        "1"
    );
    // §20.1.2.10.1 `Object.groupBy` rejects a non-callable callback.
    assert_eq!(
        ok("var r; try { Object.groupBy([1], 5); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
}

#[test]
fn proxy_own_keys_keep_symbols_and_reject_other_key_types() {
    // §10.5.11 [[OwnPropertyKeys]]: the trap's symbols reach the descriptor
    // trap as symbols, and Object.keys drops them.
    assert_eq!(
        ok(
            "var s = Symbol('k'); var seen = []; var p = new Proxy({}, { ownKeys() { return [s, 'a']; }, getOwnPropertyDescriptor(t, k) { seen.push(typeof k); return { value: 1, enumerable: true, configurable: true, writable: true }; } }); Object.assign({}, p); seen.join()"
        ),
        "symbol,string"
    );
    assert_eq!(
        ok(
            "var p = new Proxy({}, { ownKeys() { return [Symbol('x'), 'b']; }, getOwnPropertyDescriptor() { return { value: 1, enumerable: true, configurable: true }; } }); Object.keys(p).join()"
        ),
        "b"
    );
    assert_eq!(
        ok(
            "var r; try { Object.keys(new Proxy({}, { ownKeys() { return [1]; } })); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn boolean_value_of_returns_the_boolean_and_accessor_functions_are_named() {
    // §20.3.3.3 `Boolean.prototype.valueOf` returns the Boolean, not its text.
    assert_eq!(
        ok("[new Boolean(true).valueOf() === true, String(new Boolean(false))].join()"),
        "true,false"
    );
    // §10.2.9 SetFunctionName: an accessor's function is named with its prefix.
    assert_eq!(
        ok(
            "var d = Object.getOwnPropertyDescriptor(Object.prototype, '__proto__'); [d.get.name, d.set.name, d.get.length, d.set.length].join()"
        ),
        "get __proto__,set __proto__,0,1"
    );
}

/// Declares `thrown(f)`, which reports the class of the error `f` throws.
const THROWN_HELPER: &str = "function thrown(f) { try { f(); return 'none'; } catch (e) { return e instanceof TypeError ? 'TypeError' : String(e); } }";

fn with_thrown_helper(body: &str) -> String {
    format!("{THROWN_HELPER}\n{body}")
}

#[test]
fn proxy_revocable_drops_the_handler_and_every_operation_throws() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var r = Proxy.revocable({ x: 1 }, {}); var before = r.proxy.x;\
             r.revoke(); r.revoke();\
             before + ',' + thrown(function () { return r.proxy.x; }) + ',' + \
             thrown(function () { return Object.getPrototypeOf(r.proxy); }) + ',' + \
             thrown(function () { return 'x' in r.proxy; })"
        )),
        "1,TypeError,TypeError,TypeError"
    );
    assert_eq!(
        ok(
            "var r = Proxy.revocable({}, {}); [typeof r.revoke, r.revoke.length, r.revoke.name, Object.keys(r).join()].join('|')"
        ),
        "function|0||proxy,revoke"
    );
}

#[test]
fn callable_proxy_forwards_calls_to_the_apply_trap() {
    assert_eq!(
        ok("var seen = [];\
            var p = new Proxy(function (a, b) { return a + b; }, {\
              apply: function (target, self, args) { seen.push(self === undefined, args.length, args[0]); return 42; }\
            });\
            p(1, 2) + ',' + seen.join('|') + ',' + typeof p"),
        "42,true|2|1,function"
    );
    assert_eq!(
        ok("var p = new Proxy(function (a) { return a * 2; }, {}); p(21)"),
        "42"
    );
}

#[test]
fn constructable_proxy_forwards_new_to_the_construct_trap() {
    assert_eq!(
        ok("var P = new Proxy(function () { this.made = true; }, {\
              construct: function (target, args, newTarget) { return { viaTrap: args[0], sameNewTarget: newTarget === P }; }\
            });\
            var o = new P(7); o.viaTrap + ',' + o.sameNewTarget + ',' + ('made' in o)"),
        "7,true,false"
    );
    assert_eq!(
        ok("var P = new Proxy(function () { this.made = true; }, {}); var o = new P(); o.made"),
        "true"
    );
}

#[test]
fn get_own_property_descriptor_trap_keeps_the_target_invariants() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var t = {}; Object.defineProperty(t, 'x', { value: 1, configurable: false });\
             var p = new Proxy(t, { getOwnPropertyDescriptor: function () { return undefined; } });\
             thrown(function () { return Object.getOwnPropertyDescriptor(p, 'x'); })"
        )),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var p = new Proxy({}, { getOwnPropertyDescriptor: function () { return { value: 3, configurable: true }; } });\
            var d = Object.getOwnPropertyDescriptor(p, 'k'); d.value + ',' + d.writable + ',' + d.enumerable + ',' + d.configurable"
        ),
        "3,false,false,true"
    );
}

#[test]
fn define_property_trap_result_must_agree_with_the_target() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var p = new Proxy({}, { defineProperty: function () { return true; } });\
             thrown(function () { Object.defineProperty(p, 'x', { value: 1, configurable: false }); })"
        )),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var p = new Proxy({}, { defineProperty: function () { return false; } });\
            Reflect.defineProperty(p, 'x', { value: 1 }) + ',' + Object.keys(p).length"
        ),
        "false,0"
    );
}

#[test]
fn own_keys_trap_rejects_duplicates_and_missing_non_configurable_keys() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var p = new Proxy({}, { ownKeys: function () { return ['a', 'a']; } });\
             thrown(function () { return Reflect.ownKeys(p); })"
        )),
        "TypeError"
    );
    assert_eq!(
        ok(&with_thrown_helper(
            "var t = {}; Object.defineProperty(t, 'k', { value: 1, configurable: false });\
             var p = new Proxy(t, { ownKeys: function () { return []; } });\
             thrown(function () { return Reflect.ownKeys(p); })"
        )),
        "TypeError"
    );
}

#[test]
fn own_keys_trap_returns_string_and_symbol_keys_in_order() {
    assert_eq!(
        ok("var s = Symbol('k');\
            var p = new Proxy({}, { ownKeys: function () { return ['a', s]; },\
              getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });\
            var keys = Reflect.ownKeys(p); keys.length + ',' + (keys[1] === s)"),
        "2,true"
    );
}

#[test]
fn has_trap_cannot_hide_a_non_configurable_property() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var t = {}; Object.defineProperty(t, 'x', { value: 1, configurable: false });\
             var p = new Proxy(t, { has: function () { return false; } });\
             thrown(function () { return 'x' in p; })"
        )),
        "TypeError"
    );
}

#[test]
fn set_trap_false_is_reported_by_reflect_and_ignored_by_assignment() {
    assert_eq!(
        ok(
            "var p = new Proxy({}, { set: function () { return false; } });\
            Reflect.set(p, 'a', 1) + ',' + (function () { p.a = 1; return 'silent'; })()"
        ),
        "false,silent"
    );
}

#[test]
fn proxy_assignment_preserves_receiver_and_strict_refusals() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var key=Symbol('k'), calls=[]; var handler={set(t,k,v,r){calls.push(this===handler&&r===child&&(k===key||k==='x'));return false;}}; var p=new Proxy({},handler), child=Object.create(p); child.x=1; child[key]=2; var strictString=thrown(function(){'use strict';child.x=3;}); var strictSymbol=thrown(function(){'use strict';child[key]=4;}); var own=Object.create(p); Object.defineProperty(own,'x',{value:7,writable:true}); own.x=9; var direct=thrown(function(){'use strict';p.x=3;}); var directSymbol=thrown(function(){'use strict';p[key]=4;}); [calls.join(','),strictString,strictSymbol,own.x,direct,directSymbol,Object.hasOwn(child,'x')].join('|')"
        )),
        "true,true,true,true,false,false|TypeError|TypeError|9|TypeError|TypeError|false"
    );
    assert_eq!(
        ok(&with_thrown_helper(
            "var seen; var target={set value(v){seen=this;},get readonly(){return 1;}}; var p=new Proxy(new Proxy(target,{}),{}), child=Object.create(p); child.value=3; var first=seen===child; p.value=4; var second=seen===p; var refusal=thrown(function(){'use strict';p.readonly=2;}); [first,second,refusal,Reflect.set(p,'readonly',2)].join(',')"
        )),
        "true,true,TypeError,false"
    );
}

#[test]
fn get_trap_must_agree_with_a_non_writable_non_configurable_property() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var t = {}; Object.defineProperty(t, 'x', { value: 1, writable: false, configurable: false });\
             var p = new Proxy(t, { get: function () { return 2; } });\
             thrown(function () { return p.x; })"
        )),
        "TypeError"
    );
}

#[test]
fn delete_property_trap_cannot_delete_a_non_configurable_property() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var t = {}; Object.defineProperty(t, 'x', { value: 1, configurable: false });\
             var p = new Proxy(t, { deleteProperty: function () { return true; } });\
             thrown(function () { return Reflect.deleteProperty(p, 'x'); })"
        )),
        "TypeError"
    );
}

#[test]
fn get_prototype_of_trap_must_match_a_non_extensible_target() {
    assert_eq!(
        ok(&with_thrown_helper(
            "var t = Object.preventExtensions({});\
             var p = new Proxy(t, { getPrototypeOf: function () { return Array.prototype; } });\
             thrown(function () { return Object.getPrototypeOf(p); })"
        )),
        "TypeError"
    );
}

#[test]
fn proxy_on_the_prototype_chain_answers_get_and_in_with_the_child_receiver() {
    assert_eq!(
        ok("var seen;\
            var p = new Proxy({}, { get: function (t, k, receiver) { seen = receiver; return 'via-trap:' + k; } });\
            var child = Object.create(p);\
            child.foo + ',' + (seen === child)"),
        "via-trap:foo,true"
    );
    assert_eq!(
        ok(
            "var p = new Proxy({}, { has: function (t, k) { return k === 'hit'; } });\
            var child = Object.create(p);\
            ('hit' in child) + ',' + ('miss' in child)"
        ),
        "true,false"
    );
}

#[test]
fn function_prototype_methods_carry_their_spec_length_and_name() {
    assert_eq!(
        ok(
            "[Function.prototype.toString.length, Function.prototype.call.length, Function.prototype.apply.length, Function.prototype.bind.length, Function.prototype.call.name, Function.length, Function.prototype.length].join()"
        ),
        "0,1,2,1,call,1,0"
    );
    assert_eq!(
        ok(
            "var d = Object.getOwnPropertyDescriptor(Function.prototype, 'name'); [d.writable, d.enumerable, d.configurable].join()"
        ),
        "false,false,true"
    );
}

#[test]
fn apply_rejects_a_primitive_argument_array_and_reads_array_likes() {
    assert_eq!(
        ok(&with_thrown_helper(
            "thrown(function () { return Function.prototype.apply.call(function () {}, null, 1); })"
        )),
        "TypeError"
    );
    assert_eq!(
        ok(
            "Math.max.apply(null, { length: 2, 0: 3, 1: 5 }) + ',' + (function () { return arguments.length; }).apply(null, undefined)"
        ),
        "5,0"
    );
}

#[test]
fn bind_computes_length_and_name_from_the_target_own_properties() {
    assert_eq!(
        ok(
            "function f(a, b, c) {} [f.bind(null, 1).length, f.bind(null, 1, 2, 3, 4).length, f.bind().name].join('|')"
        ),
        "2|0|bound f"
    );
    assert_eq!(
        ok(
            "var g = function () {}; Object.defineProperty(g, 'name', { value: 5 }); g.bind().name + '|' + g.bind().length"
        ),
        "bound |0"
    );
    assert_eq!(
        ok(
            "var h = function () {}; Object.defineProperty(h, 'length', { value: Infinity }); String(h.bind(null, 1).length)"
        ),
        "Infinity"
    );
}

#[test]
fn has_instance_is_the_intrinsic_that_instanceof_consults() {
    assert_eq!(
        ok(
            "var d = Object.getOwnPropertyDescriptor(Function.prototype, Symbol.hasInstance);\
            [typeof d.value, d.writable, d.enumerable, d.configurable, d.value.name, d.value.length].join('|')"
        ),
        "function|false|false|false|[Symbol.hasInstance]|1"
    );
    assert_eq!(
        ok(
            "[Function.prototype[Symbol.hasInstance].call(Object, {}), Function.prototype[Symbol.hasInstance].call(1, {}), [] instanceof Array, ({}) instanceof Array].join()"
        ),
        "true,false,true,false"
    );
    assert_eq!(
        ok(
            "var C = { [Symbol.hasInstance](value) { return value === 1; } }; [1 instanceof C, 2 instanceof C].join()"
        ),
        "true,false"
    );
    assert_eq!(
        ok(&with_thrown_helper(
            "thrown(function () { return ({}) instanceof {}; })"
        )),
        "TypeError"
    );
}

#[test]
fn symbol_keyed_get_and_delete_run_the_proxy_traps() {
    assert_eq!(
        ok("var s = Symbol('s');\
            var p = new Proxy({}, { get: function (t, k) { return k === s ? 'sym' : undefined; } });\
            p[s]"),
        "sym"
    );
    assert_eq!(
        ok("var s = Symbol('s'); var seen = null;\
            var p = new Proxy({}, { deleteProperty: function (t, k) { seen = k; return true; } });\
            delete p[s]; seen === s"),
        "true"
    );
}

#[test]
fn template_substitution_ends_at_the_brace_the_tokenizer_finds() {
    // ECMA-262 12.9.6: a substitution is an expression, so a regex literal, a
    // string, a comment, an object literal or a nested template inside `${…}`
    // must not move where the substitution's closing brace is.
    assert_eq!(ok(r"`[${'a\'b'.replace(/'/g, '!')}]`"), "[a!b]");
    assert_eq!(ok("`${/}/.source}`"), "}");
    assert_eq!(ok("`${'}'}`"), "}");
    assert_eq!(ok("`a${ /* } */ 3 }b`"), "a3b");
    assert_eq!(ok("`${ {a: 1}.a }`"), "1");
    assert_eq!(ok("`x${`y${1 + 1}z`}w`"), "xy2zw");
    assert_eq!(ok("var a = 6; `${a / 2 / 1}`"), "3");
}

/// The name of the error a script throws, or `"no throw"`.
fn thrown_name(source: &str) -> String {
    let wrapped = format!(
        "var __r; try {{ {source}; __r = 'no throw'; }} catch (e) {{ __r = e.constructor.name; }} __r;"
    );
    ok(&wrapped)
}

#[test]
fn a_named_function_expressions_own_name_is_silently_immutable_in_sloppy_code() {
    // CreateImmutableBinding(name, false): sloppy writes are ignored, direct or
    // through a direct eval (ECMA-262 9.1.1.1.5 and 19.2.1.1).
    assert_eq!(
        ok("var f = function g() { g = 1; return typeof g; }; f();"),
        "function"
    );
    assert_eq!(
        ok("var f = function g() { eval('g = 1'); return typeof g; }; f();"),
        "function"
    );
    // Strict code throws on the same write.
    assert_eq!(
        thrown_name("var f = function g() { 'use strict'; g = 1; }; f()"),
        "TypeError"
    );
    // A strict eval inside sloppy code is strict itself.
    assert_eq!(
        thrown_name("var f = function g() { eval('\"use strict\"; g = 1'); }; f()"),
        "TypeError"
    );
}

#[test]
fn strict_code_throws_on_an_assignment_to_an_undeclared_name() {
    // PutValue on an unresolvable reference throws in strict code only (ECMA-262
    // 6.2.5.6); sloppy code creates the global.
    assert_eq!(
        ok(
            "'use strict'; var r; try { undeclaredStrictName = 1; r = 'no throw'; } catch (e) { r = e.constructor.name; } r;"
        ),
        "ReferenceError"
    );
    assert_eq!(
        ok("undeclaredSloppyName = 1; typeof undeclaredSloppyName"),
        "number"
    );
    // Class bodies are strict, and so is a generator declared in strict code.
    assert_eq!(
        thrown_name("class C { m() { undeclaredInClass = 1; } } new C().m()"),
        "ReferenceError"
    );
    assert_eq!(
        ok(
            "'use strict'; var r; function* gen() { yield (undeclaredInGen = 1); } try { gen().next(); r = 'no throw'; } catch (e) { r = e.constructor.name; } r;"
        ),
        "ReferenceError"
    );
}

#[test]
fn delete_follows_the_reference_it_is_given() {
    // An unresolvable reference deletes to true (ECMA-262 13.5.1.2 step 3).
    assert_eq!(
        ok("(function () { return delete unresolvableName; })()"),
        "true"
    );
    assert_eq!(
        ok("(function () { return eval('delete (unresolvableName)'); })()"),
        "true"
    );
    // A global declaration is not deletable; a configurable global property is.
    assert_eq!(ok("var keptGlobal = 1; delete keptGlobal"), "false");
    assert_eq!(
        ok(
            "globalThis.removedGlobal = 1; var r = delete removedGlobal; r + ':' + typeof removedGlobal"
        ),
        "true:undefined"
    );
    // `undefined` and `NaN` are non-configurable global properties.
    assert_eq!(ok("delete undefined"), "false");
    assert_eq!(ok("delete NaN"), "false");
}

#[test]
fn undefined_is_an_ordinary_identifier_that_is_not_writable() {
    // It can be shadowed by a declaration (ECMA-262 9.1.1.4.2 / 16.1.7).
    assert_eq!(
        ok("(function () { var undefined = 5; return undefined; })()"),
        "5"
    );
    // A sloppy write to a non-writable global is ignored; a strict one throws.
    assert_eq!(ok("undefined = 5; undefined"), "undefined");
    assert_eq!(
        ok(
            "'use strict'; var r; try { undefined = 5; r = 'no throw'; } catch (e) { r = e.constructor.name; } r;"
        ),
        "TypeError"
    );
}

#[test]
fn a_var_deleted_during_its_own_initializer_is_created_again() {
    // ECMA-262 9.1.1.2.5 step 3: the reference was resolved before the initializer
    // ran, and a sloppy write recreates the binding that `delete` removed.
    assert_eq!(
        ok("(function () { eval('var x = delete x'); return typeof x; })()"),
        "boolean"
    );
    assert_eq!(
        ok("(function () { eval('var x = delete x'); return x; })()"),
        "true"
    );
}

#[test]
fn number_prototype_is_a_number_object_with_zero_value() {
    // ECMA-262 21.1.3: `Number.prototype` has [[NumberData]] +0, so its methods
    // accept it as a receiver, and `Object.prototype.toString` names it Number.
    assert_eq!(
        ok(
            "[Number.prototype.toString(2), Number.prototype.valueOf(), Object.prototype.toString.call(Number.prototype)].join()"
        ),
        "0,0,[object Number]"
    );
    assert_eq!(ok("Number.prototype.toString.call(5)"), "5");
}

#[test]
fn string_to_number_admits_only_the_numeric_grammar() {
    // ECMA-262 7.1.4.1.1: `Infinity` is case-sensitive, and Rust's `inf`, `nan`
    // and underscore spellings are not numeric literals.
    assert_eq!(
        ok(
            "[Number('INFINITY'), Number('infinity'), Number('nan'), Number('1_000'), Number('-Infinity'), Number(' +.5 '), Number('0x1F'), Number('-0x10'), Number('5.'), Number('\\u00851')].join()"
        ),
        "NaN,NaN,NaN,NaN,-Infinity,0.5,31,NaN,5,NaN"
    );
    // `Number(undefined)` is NaN, while an absent argument is +0.
    assert_eq!(
        ok("[Number(undefined), Number(), new Number(undefined) + ''].join()"),
        "NaN,0,NaN"
    );
    assert_eq!(ok("Number.MIN_VALUE / 2"), "0");
}

#[test]
fn number_formatting_rounds_ties_up_on_the_exact_value() {
    // ECMA-262 21.1.3.2, 21.1.3.3 and 21.1.3.5 pick the larger candidate on a tie.
    assert_eq!(
        ok(
            "[(2.5).toFixed(0), (-2.5).toFixed(0), (0.5).toFixed(0), (1.25).toExponential(1), (9.99).toExponential(1), (1.5).toPrecision(1), (1.005).toFixed(2)].join()"
        ),
        "3,-3,1,1.3e+0,1.0e+1,2,1.00"
    );
    assert_eq!(
        ok(
            "[(0).toExponential(), (123456).toExponential(), (-1.5e-7).toExponential(3), (0.000001234).toPrecision(2), (1e-7).toPrecision(2), (123.456).toPrecision(4), (1e21).toFixed(2)].join()"
        ),
        "0e+0,1.23456e+5,-1.500e-7,0.0000012,1.0e-7,123.5,1e+21"
    );
    assert_eq!(ok("(12345.6789).toExponential(0)"), "1e+4");
    assert_eq!(
        ok(
            "var r = []; try { (1).toExponential(101); } catch (e) { r.push(e.name); } try { (1).toPrecision(0); } catch (e) { r.push(e.name); } r.join()"
        ),
        "RangeError,RangeError"
    );
}

#[test]
fn json_stringify_applies_replacer_space_tojson_and_raw_json() {
    // ECMA-262 25.5.2: the array replacer selects and orders keys, a function
    // replacer transforms, `space` indents, and wrappers unwrap.
    assert_eq!(
        ok("JSON.stringify({a: 1, b: 2, c: 3}, ['b', 'a'])"),
        r#"{"b":2,"a":1}"#
    );
    assert_eq!(
        ok("JSON.stringify({a: 1, b: 2}, function (k, v) { return k === 'a' ? undefined : v; })"),
        r#"{"b":2}"#
    );
    assert_eq!(
        ok("JSON.stringify({a: [1]}, null, 2)"),
        "{\n  \"a\": [\n    1\n  ]\n}"
    );
    assert_eq!(
        ok("JSON.stringify([new Number(8.5), new String('s'), new Boolean(false)])"),
        r#"[8.5,"s",false]"#
    );
    assert_eq!(
        ok("JSON.stringify({toJSON(k) { return 'K' + k; }})"),
        r#""K""#
    );
    assert_eq!(ok("JSON.stringify('\\ud800\\u0001')"), r#""\ud800\u0001""#);
    // json-parse-with-source: `rawJSON` text is emitted unchanged.
    assert_eq!(
        ok("JSON.stringify({x: JSON.rawJSON('1e1000')})"),
        r#"{"x":1e1000}"#
    );
    assert_eq!(
        ok("[JSON.isRawJSON(JSON.rawJSON('1')), JSON.isRawJSON({rawJSON: '1'})].join()"),
        "true,false"
    );
    assert_eq!(
        ok("var r; try { JSON.stringify({x: 1n}); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
}

#[test]
fn json_parse_reviver_sees_source_text_and_deletes_undefined() {
    // ECMA-262 25.5.1.1 InternalizeJSONProperty, with the json-parse-with-source
    // `context.source` for an unmodified primitive.
    assert_eq!(
        ok("JSON.parse('[1]', function (k, v, c) { return k === '0' ? c.source + '!' : v; })[0]"),
        "1!"
    );
    assert_eq!(
        ok("JSON.parse('[1,2,3]', function (k, v) { return k === '1' ? undefined : v; }).length"),
        "3"
    );
    assert_eq!(ok("JSON.parse('1e400')"), "Infinity");
    assert_eq!(
        ok("JSON.parse({ toString() { return '\"s\"'; }, valueOf() { return '1'; } })"),
        "s"
    );
    assert_eq!(
        ok("[JSON.parse.length, JSON.stringify.length, JSON.rawJSON.length].join()"),
        "2,3,1"
    );
}

#[test]
fn array_prototype_is_an_array_and_refuses_nullish_receivers() {
    // ECMA-262 23.1.3: `Array.prototype` is an Array exotic object of length 0,
    // and its methods apply ToObject to `this`, which throws for null or undefined.
    assert_eq!(
        ok("[Array.isArray(Array.prototype), Array.prototype.length].join()"),
        "true,0"
    );
    assert_eq!(
        ok(
            "var r = []; try { Array.prototype.fill.call(null, 0); } catch (e) { r.push(e.name); } try { Array.prototype.lastIndexOf.call(undefined, 1); } catch (e) { r.push(e.name); } r.join()"
        ),
        "TypeError,TypeError"
    );
    // ArraySetLength refuses a shrink past a non-configurable element: sloppy
    // code ignores the refusal, and strict code throws.
    assert_eq!(
        ok(
            "var a = [1, 2, 3]; Object.defineProperty(a, 1, {configurable: false}); a.length = 0; a.length"
        ),
        "2"
    );
    assert_eq!(
        ok(
            "'use strict'; var a = [1, 2, 3]; Object.defineProperty(a, 1, {configurable: false}); var r; try { a.length = 0; r = 'no'; } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn array_methods_that_set_length_throw_on_a_read_only_length() {
    // ECMA-262 10.1.9.2 step 2.a: `[[Set]]` on a non-writable data property returns
    // false before any [[DefineOwnProperty]], so even an unchanged length throws
    // for a built-in that writes it (strict `Set(O, "length", 0, true)`).
    assert_eq!(
        ok(
            "var r = []; var a = []; Object.defineProperty(a, 'length', {writable: false}); try { a.push(1); } catch (e) { r.push(e.name); } try { a.pop(); } catch (e) { r.push(e.name); } r.join()"
        ),
        "TypeError,TypeError"
    );
}

#[test]
fn error_constructor_installs_cause_and_to_string_is_spec_shaped() {
    // ECMA-262 20.5.1.1 and 20.5.8.1 InstallErrorCause: `cause` is copied only when
    // `options` has it, and the message is converted with ToString first.
    assert_eq!(ok("new Error('m', {cause: 3}).cause"), "3");
    assert_eq!(
        ok("Object.prototype.hasOwnProperty.call(new Error('m', {}), 'cause')"),
        "false"
    );
    assert_eq!(
        ok("Error.isError(new TypeError()) + ',' + Error.isError({})"),
        "true,false"
    );
    // ECMA-262 20.5.3.4: a primitive receiver throws, and the name and message
    // come from [[Get]] with the Error.prototype defaults.
    assert_eq!(
        ok(
            "var r = []; try { Error.prototype.toString.call(undefined); } catch (e) { r.push(e.name); } r.push(Error.prototype.toString.call({name: undefined, message: 'M'})); r.push(Error.prototype.toString.call({name: '', message: 'M'})); r.join('|')"
        ),
        "TypeError|Error: M|M"
    );
    assert_eq!(
        ok("var r; try { new Error(Symbol()); } catch (e) { r = e.name; } r"),
        "TypeError"
    );
}

#[test]
fn sloppy_duplicate_parameters_bind_last_and_strict_ones_are_refused() {
    // ECMA-262 15.2.1.1: duplicates are allowed only in sloppy functions with a
    // simple parameter list and not in a method, and the last duplicate binds.
    assert_eq!(ok("(function (a, a) { return a; })(1, 2)"), "2");
    assert_eq!(ok("new Function('a', 'a', 'return a')(1, 5)"), "5");
    assert!(eval("(function (a, a) { 'use strict'; })").is_err());
    assert!(eval("({ m(a, a) {} })").is_err());
    assert!(eval("(function (a, {a}) {})").is_err());
    assert!(eval("(function (a, ...a) {})").is_err());
}

#[test]
fn function_prototype_poisons_caller_and_arguments() {
    // ECMA-262 10.2.4 AddRestrictedFunctionProperties: both accessors read the same
    // non-extensible %ThrowTypeError%, which throws.
    assert_eq!(
        ok(
            "var d = Object.getOwnPropertyDescriptor(Function.prototype, 'caller'); [d.get === d.set, d.get === Object.getOwnPropertyDescriptor(Function.prototype, 'arguments').get, Object.isExtensible(d.get), d.enumerable, d.configurable].join()"
        ),
        "true,true,false,false,true"
    );
    assert_eq!(
        ok(
            "var r; try { (function () { 'use strict'; return function () {}; })().caller; } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn ordinary_function_prototypes_materialize_once_and_preserve_descriptors() {
    assert_eq!(
        ok(r#"
        "use strict";
        function A() {}
        function B() {}
        function C() {}
        function D() {}
        function E() {}
        const names = Reflect.ownKeys(A).join();
        const fromChild = Object.create(A).prototype;
        const d = Object.getOwnPropertyDescriptor(B, 'prototype');
        C.prototype = undefined;
        Object.defineProperty(D, 'prototype', { writable: false });
        const proxy = new Proxy(E, {});
        [names, fromChild === A.prototype, fromChild.constructor === A,
         d.value === B.prototype, d.value.constructor === B, d.writable,
         d.configurable, d.enumerable, C.prototype === undefined,
         D.prototype.constructor === D,
         !Object.getOwnPropertyDescriptor(D, 'prototype').writable,
         Reflect.get(proxy, 'prototype', {}) === E.prototype,
         new B() instanceof B, Reflect.construct(A, [], E) instanceof E].join('|')
    "#),
        "length,name,prototype|true|true|true|true|true|false|false|true|true|true|true|true|true"
    );
    assert_eq!(
        ok(r"
        function F() {}
        const child = { __proto__: F, value() { return super.prototype; } };
        const proto = child.value();
        const G = function() {};
        Object.freeze(G);
        const H = function() {};
        Object.defineProperty(H, 'prototype', { value: null });
        proto.constructor === F && G.prototype.constructor === G && H.prototype === null
    "),
        "true"
    );
}

#[test]
fn callback_prototypes_are_allocated_only_when_observed() {
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            "
        var callbacks = [];
        for (var i = 0; i < 2048; ++i) callbacks.push(function() { return 1; });
    ",
        )
        .unwrap();
    runtime.collect_garbage();
    let count = runtime.realm.object_count();
    let Some(crate::JsValue::Object(array)) = runtime.realm.global("callbacks") else {
        panic!("missing callbacks")
    };
    let Some(crate::JsValue::Object(callback)) = runtime.realm.get_property(array, "100") else {
        panic!("missing callback")
    };
    assert!(runtime.realm.has_deferred_function_prototype(callback));
    let junk = runtime.realm.create_object(None);
    runtime.gc_threshold_objects = 0;
    let first = runtime.get_member(&mut dom, callback, "prototype").unwrap();
    assert!(runtime.realm.object(junk).is_none());
    assert!(!runtime.realm.has_deferred_function_prototype(callback));
    assert_eq!(
        runtime.get_member(&mut dom, callback, "prototype").unwrap(),
        first
    );
    assert_eq!(runtime.realm.object_count(), count + 1);
    assert_eq!(runtime.transient_roots, [] as [crate::ObjectId; 0]);
}

#[test]
fn ordinary_has_instance_requires_an_object_prototype() {
    // ECMA-262 7.3.21 OrdinaryHasInstance step 5: a non-object `prototype` throws
    // once the value is an object.
    assert_eq!(
        ok(
            "var F = function () {}; F.prototype = 1; var r; try { ({}) instanceof F; r = 'no'; } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
    assert_eq!(ok("Object.prototype.toString.call(Math)"), "[object Math]");
}

#[test]
fn well_known_symbols_describe_themselves_by_their_spec_names() {
    // ECMA-262 6.1.5.1: each well-known symbol's description is `Symbol.<name>`.
    assert_eq!(
        ok("Symbol.asyncIterator.toString() + ' ' + Symbol.iterator.description"),
        "Symbol(Symbol.asyncIterator) Symbol.iterator"
    );
}

#[test]
fn function_to_string_returns_the_source_text_of_each_function_form() {
    // ECMA-262 20.2.3.5: a function written in source answers the text it was
    // parsed from, comments included and `static` excluded from a method.
    assert_eq!(
        ok("(function /* a */ f /* b */ ( ) { }).toString()"),
        "function /* a */ f /* b */ ( ) { }"
    );
    assert_eq!(
        ok(
            "Object.getOwnPropertyDescriptor({ get /* a */ x() { return 1; } }, 'x').get.toString()"
        ),
        "get /* a */ x() { return 1; }"
    );
    assert_eq!(
        ok("class /* a */ A /* b */ { m() { } }; A.prototype.m.toString()"),
        "m() { }"
    );
    assert_eq!(
        ok("(class A { static /* a */ m() {} }).m.toString()"),
        "m() {}"
    );
    assert_eq!(
        ok("(async /* a */ ( /* b */ a) => a).toString()"),
        "async /* a */ ( /* b */ a) => a"
    );
    assert_eq!(
        ok("(function* g(a, b) { yield a; }).toString()"),
        "function* g(a, b) { yield a; }"
    );
    // A built-in answers the NativeFunction form, and a bound function has no name.
    assert_eq!(
        ok("Math.max.toString()"),
        "function max() { [native code] }"
    );
    assert_eq!(
        ok("(function () {}).bind(null).toString()"),
        "function () { [native code] }"
    );
    assert_eq!(
        ok("new Function('a', 'b', 'return a + b').toString()"),
        "function anonymous(a,b\n) {\nreturn a + b\n}"
    );
}

#[test]
fn a_script_cannot_declare_a_global_function_the_global_object_refuses() {
    // ECMA-262 16.1.7 GlobalDeclarationInstantiation steps 16 and 17: a function
    // or var that CanDeclareGlobalFunction or CanDeclareGlobalVar refuses throws a
    // TypeError, and no binding of the script is created.
    assert_eq!(
        ok(
            "Object.defineProperty(this, 'frozenData', { value: 0, writable: false, enumerable: false, configurable: false });
             var outcome = []; try { eval('var pending; function frozenData() {}'); } catch (e) { outcome.push(e.constructor.name); }
             outcome.push(typeof pending); outcome.join()"
        ),
        "TypeError,undefined"
    );
    // A writable, enumerable, non-configurable data property can take the function.
    assert_eq!(
        ok(
            "Object.defineProperty(this, 'sealedGlobal', { value: 1, writable: true, enumerable: true, configurable: false }); eval('function sealedGlobal() {}'); typeof sealedGlobal"
        ),
        "function"
    );
}

#[test]
fn a_primitive_receiver_converts_as_the_primitive_not_through_its_prototype() {
    // ECMA-262 22.1.3.10: `ToString(this)` of a boolean is its string form; the
    // prototype's toString, which a user may replace, is not consulted.
    assert_eq!(
        ok(
            "var calls = 0; Boolean.prototype.toString = function () { calls++; return 'x'; };                 var r = String.prototype.isWellFormed.call(true); r + ':' + calls;"
        ),
        "true:0"
    );
}

#[test]
fn a_mapped_arguments_index_and_its_parameter_stay_in_step() {
    // The arguments object's [[GetOwnProperty]], [[Get]] and [[Set]]: a write
    // either way is seen from the other side.
    assert_eq!(
        ok(
            "function f(a, b) { a = 10; arguments[1] = 20; return [a, b, arguments[0], arguments[1]].join(); } f(1, 2)"
        ),
        "10,20,10,20"
    );
    // CreateMappedArgumentsObject: an index maps only when an argument was passed.
    assert_eq!(
        ok("function f(a, b) { b = 5; return arguments.length + ':' + arguments[1]; } f(1)"),
        "1:undefined"
    );
    // CreateMappedArgumentsObject: a repeated name maps only at its last position.
    assert_eq!(
        ok(
            "function f(a, a) { a = 'x'; return arguments[0] + ',' + arguments[1] + ',' + a; } f(1, 2)"
        ),
        "1,x,x"
    );
    assert_eq!(
        ok("function f(a) { eval('a = 8'); return arguments[0]; } f(1)"),
        "8"
    );
}

#[test]
fn an_unmapped_arguments_object_is_detached_from_its_parameters() {
    // CreateUnmappedArgumentsObject: strict code, and a non-simple parameter
    // list, get no mapping.
    assert_eq!(
        ok(
            "function f(a) { 'use strict'; a = 2; arguments[0] = 3; return a + ',' + arguments[0]; } f(1)"
        ),
        "2,3"
    );
    assert_eq!(
        ok("function f(a = 0) { a = 2; arguments[0] = 9; return a + ',' + arguments[0]; } f(1)"),
        "2,9"
    );
    assert_eq!(
        ok("function f(a, ...rest) { a = 5; return arguments[0]; } f(1, 2)"),
        "1"
    );
    // Strictness is the function's own: nested in strict code, or a class method.
    assert_eq!(
        ok(
            "(function () { 'use strict'; return (function (a) { a = 2; return arguments[0]; })(1); })()"
        ),
        "1"
    );
    assert_eq!(
        ok("class C { m(a) { a = 2; return arguments[0]; } } new C().m(1)"),
        "1"
    );
}

#[test]
fn arguments_object_is_an_ordinary_object_with_the_spec_own_properties() {
    // 20.1.3.6 builtinTag Arguments, and the own properties the creation
    // operations define.
    assert_eq!(
        ok("(function () { return Object.prototype.toString.call(arguments); })(1)"),
        "[object Arguments]"
    );
    assert_eq!(
        ok("(function () { return Array.isArray(arguments); })(1, 2)"),
        "false"
    );
    assert_eq!(
        ok("(function () { return Object.getOwnPropertyNames(arguments).join(); })(1, 2)"),
        "0,1,length,callee"
    );
    assert_eq!(
        ok(
            "(function () { 'use strict'; return Object.getOwnPropertyNames(arguments).join(); })(1, 2)"
        ),
        "0,1,length,callee"
    );
    // The `length` property is writable and configurable but not enumerable.
    assert_eq!(
        ok(
            "(function () { var d = Object.getOwnPropertyDescriptor(arguments, 'length'); return [d.value, d.writable, d.enumerable, d.configurable].join(); })(1, 2, 3)"
        ),
        "3,true,false,true"
    );
    // @@iterator is the same function object as %Array.prototype.values%.
    assert_eq!(
        ok(
            "(function () { var d = Object.getOwnPropertyDescriptor(arguments, Symbol.iterator); return [d.value === Array.prototype.values, d.writable, d.enumerable, d.configurable].join(); })()"
        ),
        "true,true,false,true"
    );
    assert_eq!(
        ok("(function () { return [...arguments].join(); })(1, 'b')"),
        "1,b"
    );
    // Indices enumerate in ascending numeric order, not string order.
    assert_eq!(
        ok(
            "(function () { return Object.keys(arguments).join(); })(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)"
        ),
        "0,1,2,3,4,5,6,7,8,9,10,11"
    );
    // for-in sees the enumerable indices only, not `length` or `callee`.
    assert_eq!(
        ok(
            "(function () { var keys = []; for (var k in arguments) keys.push(k); return keys.join(); })(7, 8)"
        ),
        "0,1"
    );
    // A descriptor read of a mapped index sees the parameter's current value.
    assert_eq!(
        ok(
            "function f(a) { a = 5; return Object.getOwnPropertyDescriptor(arguments, '0').value; } f(1)"
        ),
        "5"
    );
    // CreateListFromArrayLike reads length and the indices of an arguments object.
    assert_eq!(
        ok("function g() { return Math.max.apply(null, arguments); } g(1, 5, 3)"),
        "5"
    );
    assert_eq!(
        ok(
            "(function () { return Array.prototype.map.call(arguments, function (x) { return x * 2; }).join(); })(1, 2, 3)"
        ),
        "2,4,6"
    );
    assert_eq!(
        ok(
            "(function () { return JSON.stringify(arguments) + ' ' + Object.keys(arguments).join(); })(1, 'x')"
        ),
        "{\"0\":1,\"1\":\"x\"} 0,1"
    );
}

#[test]
fn arguments_callee_is_the_function_when_mapped_and_throws_when_unmapped() {
    // CreateMappedArgumentsObject: a mapped object's callee is the function itself.
    assert_eq!(
        ok("function f() { return arguments.callee === f; } f()"),
        "true"
    );
    // CreateUnmappedArgumentsObject: an unmapped object's callee is
    // %ThrowTypeError%, which
    // is also the getter and setter of Function.prototype.caller.
    assert_eq!(
        ok(
            "(function () { 'use strict'; var d = Object.getOwnPropertyDescriptor(arguments, 'callee'); return [d.get === Object.getOwnPropertyDescriptor(Function.prototype, 'caller').get, d.set === d.get, d.enumerable, d.configurable, 'value' in d].join(); })()"
        ),
        "true,true,false,false,false"
    );
    assert_eq!(
        ok(
            "var r; try { (function () { 'use strict'; return arguments.callee; })(); } catch (e) { r = e.name; } r"
        ),
        "TypeError"
    );
}

#[test]
fn an_arguments_object_is_reached_through_arrows_defaults_and_eval() {
    // A call builds the arguments object only for a body that can name it, so
    // every route to the enclosing function's `arguments` must still reach it.
    assert_eq!(
        ok("(function () { return (() => arguments[0])(); })(9)"),
        "9"
    );
    assert_eq!(
        ok("(function () { return (x => arguments[0] + x)(1); })(4)"),
        "5"
    );
    assert_eq!(
        ok("(function () { return ((y = arguments[0]) => y)(); })(5)"),
        "5"
    );
    // The second parameter has no argument, so its default runs.
    assert_eq!(ok("(function (a, b = arguments[0]) { return b; })(7)"), "7");
    assert_eq!(
        ok("(function (a, b = eval('arguments.length')) { return b; })(1)"),
        "1"
    );
    assert_eq!(
        ok("(function () { return eval('arguments[1]'); })(3, 6)"),
        "6"
    );
    // A nested ordinary function has its own arguments object, so the outer
    // body needs none and the inner call still sees its own three arguments.
    assert_eq!(
        ok("(function () { return (function () { return arguments.length; })(1, 2, 3); })(9)"),
        "3"
    );
}

#[test]
fn deleting_or_redefining_a_mapped_index_breaks_its_link() {
    // The arguments object's [[Delete]] and [[DefineOwnProperty]].
    assert_eq!(
        ok("function f(a) { delete arguments[0]; a = 5; return String(arguments[0]); } f(1)"),
        "undefined"
    );
    assert_eq!(
        ok(
            "function f(a) { Object.defineProperty(arguments, '0', { writable: false }); a = 9; return arguments[0]; } f(1)"
        ),
        "1"
    );
    assert_eq!(
        ok("function f(a) { Object.defineProperty(arguments, '0', { value: 7 }); return a; } f(1)"),
        "7"
    );
    assert_eq!(
        ok(
            "function f(a) { Object.defineProperty(arguments, '0', { get: function () { return 3; } }); a = 9; return arguments[0]; } f(1)"
        ),
        "3"
    );
    // A non-configurable mapped index stays mapped, and refuses delete.
    assert_eq!(
        ok(
            "function f(a) { Object.defineProperty(arguments, '0', { configurable: false }); a = 4; return delete arguments[0] + ',' + arguments[0]; } f(1)"
        ),
        "false,4"
    );
    // Freezing makes every index read-only, which unmaps it ([[DefineOwnProperty]]).
    assert_eq!(
        ok("function f(a) { Object.freeze(arguments); a = 2; return arguments[0]; } f(1)"),
        "1"
    );
    // A mapped object on a prototype chain answers for its indices.
    assert_eq!(
        ok("function f(a) { var o = Object.create(arguments); a = 6; return o[0]; } f(1)"),
        "6"
    );
}

#[test]
fn an_object_literal_method_has_no_own_caller_or_arguments() {
    // A method definition is not a plain sloppy function, so it carries neither
    // own property (ECMA-262 15.4); a plain sloppy function keeps them.
    assert_eq!(
        ok(
            "var obj = { method() {} }; obj.method.hasOwnProperty('arguments') + ':' + obj.method.hasOwnProperty('caller') + ' ' + (function plain() {}).hasOwnProperty('arguments');"
        ),
        "false:false true"
    );
}

#[test]
fn a_regexp_argument_stays_alive_while_a_native_call_collects_garbage() {
    // The regexp literal is held only by the argument list of `replace` while
    // earlier calls fill the heap, so it must be pinned until the call returns
    // (a swept object reads back as a prototype-less tombstone).
    assert_eq!(
        ok(
            "var r; try { for (var j = 0; j < 43158; j++) { String.fromCharCode(j).replace(/\\S+/g, 'x'); } r = String.fromCharCode(43158).replace(/\\S+/g, 'x'); } catch (e) { r = 'ERR ' + e.message; } r;"
        ),
        "x"
    );
}

#[test]
fn regexp_compile_is_refused_for_an_instance_without_legacy_features() {
    // Annex B.2.4.1 step 3: a subclass instance has no [[LegacyFeaturesEnabled]],
    // so `compile` throws; a RegExp made by %RegExp% recompiles in place.
    assert_eq!(
        ok(
            "var s = new (class extends RegExp {})(''); var r; try { s.compile(); r = 'no'; } catch (e) { r = e.constructor.name; } r;"
        ),
        "TypeError"
    );
    assert_eq!(ok("var p = /a/; p.compile('b'); p.source;"), "b");
}

#[test]
fn literal_computed_member_keys_fold_to_named_access() {
    // Bracket notation with a literal key is constant: the parser folds it to
    // a named member, which must keep ToPropertyKey semantics for escapes,
    // numeric/boolean keys and lone surrogates, in reads, calls and writes.
    assert_eq!(
        ok(r#"
            var o = {a: 1, "b-c": 2, \u0064: 3, 4: 5, true: 6};
            var lone = {};
            lone["\uD800"] = 9;
            var calls = 0;
            var f = {a: 1, m: function () { calls++; return this.a; }};
            var sum = o["a"] + o['b-c'] + o["\u0064"] + o[4] + o[true] + f["m"]() + (o?.["a"] ?? 0) + lone["\uD800"];
            var x = {v: 1};
            x["v"] += 2;
            x["v"]++;
            ++x["v"];
            [sum, calls, x.v].join();
        "#),
        "28,1,5"
    );
}

#[test]
fn member_assignment_paths_keep_evaluation_order_and_setters() {
    assert_eq!(
        ok(r#"
            var log = [];
            var stored = 10;
            var o = {get v() { log.push("get"); return stored; }, set v(x) { log.push("set:" + x); stored = x; }};
            o.v += (log.push("rhs"), 5);
            var r = o.v++;
            o.v ||= 99;
            [log.join("|"), r].join("/");
        "#),
        "get|rhs|set:15|get|set:16|get/15"
    );
    assert_eq!(
        ok(r#"
            var order = "";
            var target = null;
            try { target["k" + (order += "key")] = (order += "value"); } catch (e) { order += ":" + e.name; }
            order;
        "#),
        "keyvalue:TypeError"
    );
}

#[test]
fn constructor_observable_prototypes_and_dataview_bounds() {
    assert_eq!(
        ok(r"
        var p={}; var seen=[];
        var nt=function(){}.bind(null);
        Object.defineProperty(nt,'prototype',{get(){seen.push('get');return p}});
        var value={x:2};
        var a=Reflect.construct(Object,[value],nt);
        var b=Reflect.construct(Array,[9,8],nt);
        var c=Reflect.construct(Number,[{valueOf(){seen.push('number');return 5}}],nt);
        var d=Reflect.construct(String,[{toString(){seen.push('string');return 'x'}}],nt);
        var e=Reflect.construct(Boolean,[true],nt);
        var f=Reflect.construct(Date,[0],nt);
        var g=Reflect.construct(ArrayBuffer,[3],nt);
        var h=Reflect.construct(SharedArrayBuffer,[3],nt);
        var i=Reflect.construct(DataView,[g,1],nt);
        var checks=[a!==value,Object.getPrototypeOf(a)===p,Array.isArray(b),b[0]===9,b.length===2,
           Number.prototype.valueOf.call(c)===5,String.prototype.valueOf.call(d)==='x',
           Boolean.prototype.valueOf.call(e),Date.prototype.getTime.call(f)===0,
           Object.getPrototypeOf(g)===p,Object.getPrototypeOf(h)===p,Object.getPrototypeOf(i)===p,
           Boolean.prototype.valueOf()===false];
        var rb=new ArrayBuffer(4,{maxByteLength:8});
        var nt2=function(){}.bind(null);
        Object.defineProperty(nt2,'prototype',{get(){rb.resize(2);return null}});
        try {Reflect.construct(DataView,[rb,1,2],nt2);checks.push(false)}
        catch(err){checks.push(err instanceof RangeError)}
        checks.every(Boolean) && seen.join(',')==='get,get,number,get,string,get,get,get,get,get,get'
    "),
        "true"
    );
}

#[test]
fn symbol_registry_functions_are_real_own_properties_and_coerce_keys_once() {
    assert_eq!(
        ok(r"
            var effects=[], key={toString(){effects.push('string');return 'registry';},valueOf(){effects.push('value');return 2;}};
            var a=Symbol.for(key), b=Symbol.for('registry'), c=Symbol(key);
            var desc=Object.getOwnPropertyDescriptor(Symbol,'iterator');
            var forDesc=Object.getOwnPropertyDescriptor(Symbol,'for');
            [
              a===b, c!==a, Symbol.keyFor(a), c.description, effects.join(','),
              Symbol.for(undefined)===Symbol.for(), Symbol.keyFor(Symbol('registry'))===undefined,
              [desc.writable,desc.enumerable,desc.configurable].join(','),
              [typeof forDesc.value,forDesc.writable,forDesc.enumerable,forDesc.configurable].join(','),
              Symbol.length, Symbol.for.length, Symbol.keyFor.length
            ].join('|')
        "),
        "true|true|registry|registry|string,string|true|true|false,false,false|function,true,false,true|0|1|1"
    );
    assert_eq!(
        ok(
            "var out=[]; for (var action of [()=>Symbol(Symbol()),()=>Symbol.for(Symbol()),()=>Symbol.keyFor(1),()=>new Symbol()]) {try{action();out.push('unexpected');}catch(e){out.push(e.name);}} out.join(',')"
        ),
        "TypeError,TypeError,TypeError,TypeError"
    );
}

#[test]
fn symbol_wrapper_uses_observable_primitive_conversion_and_construct_rejection() {
    assert_eq!(
        ok(r"
          var sym=Symbol('token'), wrapper=Object(sym), proto=Symbol.prototype;
          var desc=Object.getOwnPropertyDescriptor(proto,Symbol.toPrimitive);
          var out=[desc.value.call(wrapper)===sym, desc.value.length,
                   desc.value.name,desc.writable,desc.configurable,
                   Object.getPrototypeOf(Reflect.construct(function(){},[],Symbol))===proto];
          Object.defineProperty(proto,Symbol.toPrimitive,{value:null});
          out.push(String(wrapper));
          delete proto[Symbol.toPrimitive];
          var calls=0;
          Object.defineProperty(proto,'valueOf',{get(){calls++;return function(){return 9;};}});
          out.push(wrapper+1,calls,String(wrapper),calls);
          out.join('|')
        "),
        "true|1|[Symbol.toPrimitive]|false|true|true|Symbol(token)|10|1|Symbol(token)|1"
    );
}

#[test]
fn default_derived_construct_forwards_list_without_iterator_but_explicit_super_spreads() {
    assert_eq!(
        ok(
            "class A { constructor(v) { this.v = v; }} class B extends A { field = 8; } class C extends A { constructor(...a) { super(...a); }} var called = 0; var save = Array.prototype[Symbol.iterator]; Array.prototype[Symbol.iterator] = function() { called++; throw 42; }; var b = new B(3); var x; try { new C(4); } catch (e) { x = e; } Array.prototype[Symbol.iterator] = save; [b.v,b.field,x,called,B.length].join()"
        ),
        "3,8,42,1,0"
    );
}

#[test]
fn super_preserves_returned_object_and_resolves_live_parent() {
    assert_eq!(
        ok(
            "var original = Object.create(null); function A() { return original; } class B extends A { field = 9; } class C extends A { constructor(){ super(); }} var b = new B(); var c = new C(); var kept = (b === original && c === original && Object.getPrototypeOf(original) === null && b.field === 9); function X() { this.x = 11; } Object.setPrototypeOf(B,X); Object.setPrototypeOf(C,X); [kept,new B().x,new C().x].join()"
        ),
        "true,11,11"
    );
}

#[test]
fn intrinsic_new_target_prototypes_and_collection_adder_before_iteration() {
    assert_eq!(
        ok(
            "var seen = []; class M extends Map { set(k,v) { seen.push(Object.getPrototypeOf(this) === M.prototype,k); return super.set(k,v); }} var m = new M([[1,2]]); class S extends Set { add(v) { seen.push(this instanceof S,v); return super.add(v); }} var s = new S([3]); class W extends WeakMap {} var key = {}; var w = new W([[key,6]]); class V extends WeakSet {} var v = new V([key]); class P extends Promise {} var p = new P(()=>{}); class E extends AggregateError {} var e = new E([1],'x',{cause:2}); class F extends Function {} var f = new F('return 5'); [seen.join('|'), m.get(1),s.has(3),w instanceof W,w.get(key),v instanceof V,v.has(key),p instanceof P,e instanceof E,e.errors[0],e.cause,f instanceof F,f()].join()"
        ),
        "true|1|true|3,2,true,true,6,true,true,true,true,1,2,true,5"
    );
}

#[test]
fn intrinsic_new_target_fallback_survives_rebinding_and_observes_proxy_get() {
    assert_eq!(
        ok(
            "var a = []; function Target(){} Target.prototype = null; var base = [Map,Set,WeakMap,WeakSet,Promise,AggregateError,Function]; var protos = base.map(x=>x.prototype); for(var i=0;i<base.length;i++){ var c=base[i]; var args=c===Promise?[()=>{}]:c===AggregateError?[[]]:[]; a.push(Object.getPrototypeOf(Reflect.construct(c,args,Target))===protos[i]); } var log=[]; var nt = new Proxy(function(){},{get(t,k){log.push(k);return t[k];}}); nt.prototype = {set(k,v){log.push(k+':'+v);}}; Reflect.construct(Map,[[[2,3]]],nt); [a.join('|'),log.join('|')].join()"
        ),
        "true|true|true|true|true|true|true,prototype|2:3"
    );
}

#[test]
fn aggregate_error_constructor_inherits_error_and_has_builtin_metadata() {
    assert_eq!(
        ok(
            "var name=Object.getOwnPropertyDescriptor(AggregateError,'name'), len=Object.getOwnPropertyDescriptor(AggregateError,'length'); [Object.getPrototypeOf(AggregateError)===Error,name.value,name.writable,name.enumerable,name.configurable,len.value,len.writable,len.enumerable,len.configurable].join()"
        ),
        "true,AggregateError,false,false,true,2,false,false,true"
    );
}

#[test]
fn aggregate_error_observes_array_iterator_and_cause_before_errors() {
    assert_eq!(
        ok(
            "var trace=[]; var source=[0]; Object.defineProperty(source,Symbol.iterator,{get(){trace.push('iterator');return function*(){yield 7}}}); var message={toString(){trace.push('message');return 'ok'}}; var options={get cause(){trace.push('cause');return 6}}; var error=new AggregateError(source,message,options); [trace.join('|'),error.message,error.cause,error.errors.join()].join()"
        ),
        "message|cause|iterator,ok,6,7"
    );
}

#[test]
fn global_lexical_bindings_are_not_window_properties() {
    assert_eq!(
        ok(
            "let leX=4; const coX=5; class ClX{}; [leX,coX,typeof ClX,Object.hasOwn(globalThis,'leX'),Object.hasOwn(globalThis,'coX'),Object.hasOwn(globalThis,'ClX')].join()"
        ),
        "4,5,function,false,false,false"
    );
    assert_eq!(
        ok("const self=19; [self,globalThis.self===globalThis].join()"),
        "19,true"
    );
    assert_eq!(
        ok(
            "const innerWidth=99; let onload=23; [innerWidth,globalThis.innerWidth!==99,onload,typeof globalThis.onload].join()"
        ),
        "99,true,23,object"
    );
}

#[test]
fn global_lexical_shadowing_is_independent_of_configurable_data_and_accessor_properties() {
    assert_eq!(
        ok(
            "Object.defineProperty(globalThis,'leX',{value:7,writable:false,configurable:true});let leX=19;leX++;[leX,globalThis.leX,Object.getOwnPropertyDescriptor(globalThis,'leX').writable].join()"
        ),
        "20,7,false"
    );
    assert_eq!(
        ok(
            "var tr=[];Object.defineProperty(globalThis,'leX',{configurable:true,get(){tr.push('get');return 7},set(v){tr.push('set')}});let leX=19;leX++;[leX,tr.join('|'),globalThis.leX,tr.join('|')].join()"
        ),
        "20,,7,get"
    );
    assert_eq!(
        ok(
            "let leX=4;globalThis.leX=17;var d=delete globalThis.leX;var b=delete leX;[d,b,leX,Object.hasOwn(globalThis,'leX')].join()"
        ),
        "true,false,4,false"
    );
}

#[test]
fn global_lexical_eval_and_with_resolve_the_declarative_record() {
    assert_eq!(
        ok(
            "let leX=8;var t=(0,eval)('leX+=2');var u=Function('return leX')();[t,u,leX,typeof globalThis.leX].join()"
        ),
        "10,10,10,undefined"
    );
    assert_eq!(
        ok("let leX=4;var q;with({leX:8}){leX++;q=leX;}[q,leX,typeof globalThis.leX].join()"),
        "9,4,undefined"
    );
    assert_eq!(
        ok("const leX=8;var t;try{leX=9}catch(e){t=e.name};[leX,t,typeof globalThis.leX].join()"),
        "8,TypeError,undefined"
    );
    assert_eq!(
        ok("var r;try{r=leX}catch(e){r=e.name};let leX=8;[r,leX].join()"),
        "ReferenceError,8"
    );
}

#[test]
fn global_lexical_conflicts_are_atomic_before_script_execution() {
    for source in ["let undefined=1;", "const location=42;"] {
        assert_eq!(eval(source).unwrap_err().kind(), JsErrorKind::Syntax);
    }
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            "var priorVar=7;let priorLex=8;globalThis.marker=0",
        )
        .unwrap();
    for source in [
        "let newLex;let priorVar;marker++",
        "let newLex;let priorLex;marker++",
        "let newLex;var priorLex;marker++",
        "let newLex;function priorLex(){};marker++",
        "let newLex;let undefined;marker++",
    ] {
        assert_eq!(
            runtime.execute(&mut dom, source).unwrap_err().kind(),
            JsErrorKind::Syntax,
            "{source}"
        );
        assert_eq!(
            runtime
                .execute(&mut dom, "[typeof newLex,marker,priorVar,priorLex].join()")
                .unwrap()
                .value
                .to_js_string()
                .to_lossy(),
            "undefined,0,7,8"
        );
    }
    assert_eq!(
        runtime
            .execute(&mut dom, "let newLex=9; newLex")
            .unwrap()
            .value
            .to_js_string()
            .to_lossy(),
        "9"
    );
}

#[test]
fn global_lexical_values_are_gc_roots_per_realm() {
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    let initial = runtime.current_realm();
    runtime
        .execute(&mut dom, "let kept={n:1}; const read=()=>kept.n")
        .unwrap();
    let other = runtime.create_realm(&mut dom);
    runtime.with_realm(other, |runtime| {
        runtime
            .execute(&mut dom, "let kept={n:2}; const read=()=>kept.n")
            .unwrap();
    });
    runtime.collect_garbage();
    for (realm, expected) in [(initial, "1,false"), (other, "2,false")] {
        runtime.with_realm(realm, |runtime| {
            assert_eq!(
                runtime
                    .execute(&mut dom, "[read(),Object.hasOwn(globalThis,'kept')].join()")
                    .unwrap()
                    .value
                    .to_js_string()
                    .to_lossy(),
                expected
            );
        });
    }
}

#[test]
fn global_lexicals_can_shadow_configurable_var_bindings_but_not_restricted_ones() {
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime.execute(&mut dom, "eval('var fromEval=2; function fromEvalFn(){}'); Object.defineProperty(globalThis,'existing',{value:3,writable:true,configurable:true}); var normalVar=10").unwrap();
    runtime.execute(&mut dom, "var existing;").unwrap();
    let outcome = runtime.execute(&mut dom, "let fromEval=4; const fromEvalFn=5; let existing=6; [fromEval,fromEvalFn,existing,globalThis.fromEval,typeof globalThis.fromEvalFn,globalThis.existing].join()").unwrap();
    assert_eq!(
        outcome.value.to_js_string().to_lossy(),
        "4,5,6,2,function,3"
    );
    assert_eq!(
        runtime
            .execute(&mut dom, "let normalVar=7;")
            .unwrap_err()
            .kind(),
        JsErrorKind::Syntax
    );
}

#[test]
fn global_script_functions_redefine_configurable_properties_without_using_accessor_setters() {
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime.execute(&mut dom, "var calls=0; Object.defineProperty(globalThis,'ordinary',{value:1,writable:false,configurable:true});Object.defineProperty(globalThis,'accessor',{get(){return 2},set(v){calls++},configurable:true});Object.defineProperty(globalThis,'fixed',{value:3,writable:true,enumerable:true,configurable:false});Object.preventExtensions(globalThis)").unwrap();
    let outcome = runtime.execute(&mut dom, "function ordinary(){return 4} function accessor(){return 5} function fixed(){return 6} var out=[ordinary(),accessor(),fixed(),calls];for(var n of ['ordinary','accessor','fixed']){var d=Object.getOwnPropertyDescriptor(globalThis,n);out.push(d.writable,d.enumerable,d.configurable)}out.join()");
    // The global is non-extensible; use only existing names for temporary values.
    assert_eq!(outcome.unwrap_err().kind(), JsErrorKind::Type);
    let outcome = runtime.execute(&mut dom, "function ordinary(){return 4} function accessor(){return 5} function fixed(){return 6} [ordinary(),accessor(),fixed(),calls,['ordinary','accessor','fixed'].map(n=>{const d=Object.getOwnPropertyDescriptor(globalThis,n);return [d.writable,d.enumerable,d.configurable].join()}).join('|')].join()").unwrap();
    assert_eq!(
        outcome.value.to_js_string().to_lossy(),
        "4,5,6,0,true,true,false|true,true,false|true,true,false"
    );
}

#[test]
fn object_native_receivers_prototypes_and_entries_follow_observable_order() {
    assert_eq!(
        ok(r"
        var P=Object.prototype, gd=Object.getOwnPropertyDescriptor(P,'__proto__');
        var log=[], marker={};
        var key={toString(){log.push('key');throw marker}};
        try { P.hasOwnProperty.call(null,key); } catch(e){log.push(e===marker)}
        try { P.__defineGetter__.call(null,key,()=>1); } catch(e){log.push(e instanceof TypeError)}
        try { P.__lookupGetter__.call(undefined,key); } catch(e){log.push(e instanceof TypeError)}
        var target={}, other={};
        var proxy=new Proxy(target,{getPrototypeOf(){log.push('get-proto');return other},
            setPrototypeOf(t,p){log.push(p===other);return Reflect.setPrototypeOf(t,p)}});
        log.push(gd.get.call(Object.create(null))===null);
        log.push(gd.get.call(proxy)===other); gd.set.call(proxy,other);
        log.push(Object.getPrototypeOf(target)===other);
        try { Object.setPrototypeOf(P,{}); } catch(e){log.push(e instanceof TypeError)}
        log.push(Object.getPrototypeOf(P)===null);
        Object.defineProperty(Boolean.prototype,'toString',{configurable:true,get:function(){'use strict';log.push(typeof this);return function(){'use strict';return typeof this}}});
        log.push(P.toLocaleString.call(true));
        var closed=0, bad={ [Symbol.iterator](){return {next(){return {done:false,value:1}},return(){closed++;return {}}}}};
        try {Object.fromEntries(bad)}catch(e){log.push(e instanceof TypeError)}
        log.push(closed);
        var entries=Object.fromEntries([['__proto__',1],['a',2]]);
        log.push(entries.__proto__===1 && Object.getPrototypeOf(entries)===P);
        log.push(Object.is(NaN,NaN),!Object.is(-0,+0),Object.keys.length===1,Object.entries.length===1,Object.values.length===1);
        for(var f of [Object.is,Object.fromEntries]) {try {new f();log.push('wrong')}catch(e){log.push(e instanceof TypeError)}}
        log.join(',')
    "),
        "key,true,true,true,true,get-proto,true,true,true,true,true,boolean,boolean,true,1,true,true,true,true,true,true,true,true"
    );
}

#[test]
fn class_field_initializer_and_arrows_have_their_own_undefined_new_target() {
    assert_eq!(
        ok(r"
            let values=[];
            class Base {
                a = new.target;
                b = eval('new.target');
                c = () => new.target;
                d = eval('() => new.target');
                constructor() {
                    values.push(new.target === Derived);
                    class Inner {
                        static x = new.target;
                        static y = () => new.target;
                        static { values.push(new.target === undefined); }
                    }
                    values.push(Inner.x === undefined, Inner.y() === undefined);
                }
            }
            class Derived extends Base {}
            let d=new Derived();
            values.push(d.a===undefined,d.b===undefined,d.c()===undefined,d.d()===undefined);
            function Outer(){ return d.c() === undefined; }
            values.push(Outer());
            values.join('|')
        "),
        "true|true|true|true|true|true|true|true|true"
    );
}

#[test]
fn new_evaluates_arguments_before_rejecting_a_primitive_constructor() {
    assert_eq!(
        ok(r"
        let seen=[];
        let bad=5;
        try { new bad(bad=function(){},seen.push('arg')); }
        catch(e){seen.push(e.name)}
        try { new (0)((()=>{throw 'argument exception'})()); }
        catch(e){seen.push(e)}
        seen.join('|')
    "),
        "arg|TypeError|argument exception"
    );
}

#[test]
fn grouped_optional_calls_preserve_reference_and_only_short_circuit_the_chain() {
    assert_eq!(
        ok(r"
        let result=[], a={b(){return this.x}, x:42}, absent=null, key=Symbol('key');
        result.push((a?.b)(),(a?.b)?.(),a.b?.(),a?.b(),(a?.['b'])());
        result.push((absent?.b)?.()===undefined);
        try {(absent?.b)()}catch(e){result.push(e.name)}
        try {absent.b?.()}catch(e){result.push(e.name)}
        try {absent['b']?.()}catch(e){result.push(e.name)}
        let items=[undefined];a[key]=null;
        result.push(items[0]?.()===undefined,a[key]?.()===undefined);
        result.join('|')
    "),
        "42|42|42|42|42|true|TypeError|TypeError|TypeError|true|true"
    );
}

#[test]
fn ecmascript_identifier_properties_use_id_not_xid() {
    assert_eq!(
        ok(r"
        let a゛=1, \u037A=2;
        let result = a\u309B + ͺ;
        let re=/(?<a゛>x)\k<a゛>/u;
        [result,re.test('xx')].join('|')
    "),
        "3|true"
    );
}

#[test]
fn strict_object_environment_writes_reject_a_binding_removed_by_its_getter() {
    assert_eq!(
        ok(r"
        let scope = {get key(){delete this.key; return 2}}, seen=[];
        with(scope) {
            (function(){'use strict';try{key += 4}catch(e){seen.push(e.name)}})();
        }
        seen.push('key' in scope);
        let scope2={get key(){delete this.key;return 2}};
        with(scope2){key++}
        seen.push(scope2.key);
        seen.join('|')
    "),
        "ReferenceError|false|3"
    );
}

#[test]
fn array_refused_index_write_respects_the_syntactic_strictness() {
    assert_eq!(
        ok(r"
        let a=[]; let out=[];
        Object.defineProperty(a,'1',{get(){return 3},configurable:true});
        a[1]=4;
        out.push(a[1]);
        Object.defineProperty(a,'0',{value:5,writable:false});
        a[0]=9;
        out.push(a[0]);
        try{(function(){'use strict';a[0]=9})()}catch(e){out.push(e.name)}
        try{(function(){'use strict';a[1]=9})()}catch(e){out.push(e.name)}
        out.join('|')
    "),
        "3|5|TypeError|TypeError"
    );
}

#[test]
fn empty_accessors_remain_accessors_in_ordinary_dense_and_proxy_descriptors() {
    assert_eq!(
        ok(r"
        let obj={}, arr=[], sym=Symbol('a'), out=[];
        for (let pair of [[obj,'p'],[arr,'1'],[obj,sym]]) {
            let [o,k]=pair;
            Object.defineProperty(o,k,{get:undefined,set:undefined,configurable:true});
            let before=Object.getOwnPropertyDescriptor(o,k);
            out.push('get' in before, 'set' in before,!('value' in before),o[k]===undefined);
            o[k]=9;
            out.push(o[k]===undefined);
            Object.defineProperty(o,k,{value:7});
            let after=Object.getOwnPropertyDescriptor(o,k);
            out.push(after.value===7,!('get' in after),!after.writable);
        }
        let target={};Object.defineProperty(target,'x',{set:undefined});
        let proxy=new Proxy(target,{getOwnPropertyDescriptor(){return {get:undefined,set:undefined}}});
        let d=Object.getOwnPropertyDescriptor(proxy,'x');
        out.push('get' in d,'set' in d,!('value' in d));
        out.every(Boolean)
    "),
        "true"
    );
}

#[test]
fn inherited_readonly_string_data_never_creates_an_own_shadow() {
    assert_eq!(
        ok(r"
        let proto={};Object.defineProperty(proto,'x',{value:7,writable:false});
        let o=Object.create(proto),out=[];
        o.x=9;out.push(o.x===7,!o.hasOwnProperty('x'));
        try{(function(){'use strict';o.x=2})()}catch(e){out.push(e.name==='TypeError')}
        let a=Object.create(proto);out.push(Reflect.set(a,'x',3)===false,!a.hasOwnProperty('x'));
        out.every(Boolean)
    "),
        "true"
    );
}

#[test]
fn annex_b_call_assignment_evaluates_the_call_but_not_the_rhs() {
    assert_eq!(
        ok(r#"
        var log=[];
        function f(){log.push('f');return {valueOf(){log.push('coerce');return 8}}}
        function g(){log.push('g')}
        try{f()=g()}catch(e){log.push(e.name)}
        try{f()+=g()}catch(e){log.push(e.name)}
        try{++f()}catch(e){log.push(e.name)}
        try{f()++}catch(e){log.push(e.name)}
        try{for(f() in {a:1}) {}}catch(e){log.push(e.name)}
        try{for(f() of [1]) {}}catch(e){log.push(e.name)}
        try{eval('"use strict"; f()=g()')}catch(e){log.push(e.name)}
        log.join('|')
    "#),
        "f|ReferenceError|f|ReferenceError|f|ReferenceError|f|ReferenceError|f|ReferenceError|f|ReferenceError|SyntaxError"
    );
}

#[test]
fn sloppy_for_in_initializer_runs_once_before_enumeration_and_var_is_global() {
    assert_eq!(
        ok(r"
        var effects=0, seen=[];
        var cached;
        outer: for(var k=(++effects,-1) in cached=k,{a:1,b:2}) {
          seen.push(k);
          continue outer;
        }
        seen.push(effects,cached);
        try{throw 'catch'}catch(err){
            seen.push(err);
            for(var err in {property:0}){}
            seen.push(err);
        }
        seen.push(typeof err,typeof globalThis.err);
        seen.join('|')
    "),
        "a|b|1|-1|catch|property|undefined|undefined"
    );
}

#[test]
fn unicode_line_continuations_in_string_and_template_literals_are_empty() {
    assert_eq!(
        ok("['a\\\u{2028}b','a\\\u{2029}b',`a\\\u{2028}b`,`a\\\u{2029}b`].join(',')"),
        "ab,ab,ab,ab"
    );
    // Unescaped Unicode separators are valid string characters.
    assert_eq!(ok("'a\u{2028}b'.length"), "3");
}

#[test]
fn proper_tail_calls_replace_strict_frames_and_keep_reference_semantics() {
    assert_eq!(
        ok(r"
            function f(n,v){'use strict';return n===0?v:f(n-1,v+1)}
            f(100000,0)
        "),
        "100000"
    );
    assert_eq!(
        ok(r"
            const obj={base:17,run(n){'use strict';return n===0?this.base:obj.run(n-1)}};
            obj.run(12000)
        "),
        "17"
    );
    assert_eq!(
        ok(r"
            function f(_,n){'use strict';return n===0?29:f`${n-1}`}
            f(null,12000)
        "),
        "29"
    );
    assert_eq!(
        ok(r"
            function f(n){'use strict';return n===0?31:f.call(undefined,n-1)}
            f(12000)
        "),
        "31"
    );
    assert_eq!(
        ok(r"
            function f(n){'use strict';return n===0?37:proxy(n-1)}
            const proxy=new Proxy(f,{apply(t,r,a){'use strict';return Reflect.apply(t,r,a)}});
            proxy(12000)
        "),
        "37"
    );
}

#[test]
fn proper_tail_call_does_not_discard_try_handlers_or_direct_eval_scope() {
    assert_eq!(
        ok(r"
            let log=[];
            function fail(){throw 5}
            function inner(){'use strict';try{return fail()}catch(e){log.push(e);return 7}finally{log.push(9)}}
            function evaluate(){'use strict';let local=11;return eval('local')}
            [inner(),log.join('/'),evaluate()].join('|')
        "),
        "7|5/9|11"
    );
}

#[test]
fn dynamic_source_retains_isolated_utf16_units_in_literals_and_template_substitutions() {
    assert_eq!(
        ok(r#"
            let lone=String.fromCharCode(0xd834);
            let replacement=String.fromCharCode(0xfffd);
            let direct=eval("'"+lone+replacement+"'");
            let regex=eval('/'+lone+'/');
            let escaped=eval('/\\'+lone+'/');
            let cooked=eval('`'+lone+'${"'+replacement+'"}`');
            let raw=eval('String.raw`'+lone+'${"'+replacement+'"}`');
            let func=new Function("return '"+lone+"'");
            let nested=eval('(function(){return "'+lone+'";})');
            [direct.charCodeAt(0),direct.charCodeAt(1),
             regex.source.charCodeAt(0),regex.test(lone),regex.test(replacement),
             escaped.source.charCodeAt(1),cooked.charCodeAt(0),cooked.charCodeAt(1),
             raw.charCodeAt(0),raw.charCodeAt(1),func().charCodeAt(0),
             func.toString().includes(lone),nested.toString().includes(lone)].join()
        "#),
        "55348,65533,55348,true,false,55348,55348,65533,55348,65533,55348,true,true"
    );
}

#[test]
fn super_symbol_assignment_and_update_use_the_real_property_key_and_receiver() {
    assert_eq!(
        ok(r"
            const key=Symbol('k');
            class A {get [key](){return this.n}set [key](v){this.n=v}}
            class B extends A {constructor(){super();this.n=1;super[key]=5;super[key]++}}
            const b=new B();
            [b.n,Object.hasOwn(b,'Symbol(k)'),Object.hasOwn(b,key)].join()
        "),
        "6,false,false"
    );
}

#[test]
fn annex_b_call_assignment_does_not_admit_import_calls_or_logical_assignment() {
    for source in [
        "f() &&= 1;",
        "(f()) ||= 1;",
        "f() ??= 1;",
        "import('x') = 1;",
        "import('x') += 1;",
        "++import('x');",
        "import('x')++;",
        "import.defer('x') = 1;",
    ] {
        let result = crate::CompiledScript::compile(source, &crate::RuntimeLimits::default());
        assert!(result.is_err(), "{source} must be an early SyntaxError");
    }
    for source in ["f() = 1;", "f() += 1;", "++f();", "f()++;"] {
        assert!(
            crate::CompiledScript::compile(source, &crate::RuntimeLimits::default()).is_ok(),
            "{source}"
        );
    }
}

#[test]
fn super_set_skips_the_receivers_unrelated_inherited_readonly_property() {
    assert_eq!(
        ok(r"
            class Base {}
            class Derived extends Base { setValue(){super.x=8} }
            Object.defineProperty(Derived.prototype,'x',{value:3,writable:false});
            const a=new Derived(); a.setValue();
            [a.x,Object.hasOwn(a,'x')].join()
        "),
        "8,true"
    );
}

#[test]
fn auto_accessors_have_real_private_storage_and_prototype_descriptors() {
    assert_eq!(
        ok(r"
            const symbol=Symbol('s');
            class A {
                accessor value=3;
                accessor [symbol]=4;
                accessor #private=5;
                static accessor count=10;
                getPrivate(){return this.#private}
                setPrivate(v){this.#private=v}
            }
            const a=new A(), b=new A();
            const d=Object.getOwnPropertyDescriptor(A.prototype,'value');
            let invalid=false;try{d.get.call({})}catch(e){invalid=e instanceof TypeError}
            a.value=7;a[symbol]=8;a.setPrivate(9);
            A.count=11;
            [Object.hasOwn(a,'value'),d.get.name,d.set.length,d.enumerable,
             invalid,a.value,b.value,a[symbol],b[symbol],a.getPrivate(),b.getPrivate(),A.count].join()
        "),
        "false,get value,1,false,true,7,3,8,4,9,5,11"
    );
}

#[test]
fn collection_aliases_and_resizable_integer_indices_have_native_invariants() {
    assert_eq!(
        ok(r"
        const out=[Set.prototype.keys===Set.prototype.values,
            Set.prototype.keys===Set.prototype[Symbol.iterator],
            Set.prototype.keys.name,Map.prototype.keys!==Map.prototype.values];
        const rab=new ArrayBuffer(8,{maxByteLength:16});
        for(const v of [new Uint8Array(rab),new Uint8Array(rab,0,0),new Uint8Array(rab,0,2)]){
            out.push(Reflect.preventExtensions(v),Object.isExtensible(v));
            try{Object.freeze(v);out.push('bad')}catch(e){out.push(e.name)}
        }
        const fixed=new Uint8Array(0);out.push(Reflect.preventExtensions(fixed),Object.isExtensible(fixed));
        const sab=new SharedArrayBuffer(8,{maxByteLength:16});
        out.push(Reflect.preventExtensions(new Uint8Array(sab,0,2)),Reflect.preventExtensions(new Uint8Array(sab)));
        out.join('|')
    "),
        "true|true|values|true|false|true|TypeError|false|true|TypeError|false|true|TypeError|true|false|true|false"
    );
}

#[test]
fn iterator_from_preserves_primitive_receiver_and_proxy_get_prototype() {
    assert_eq!(
        ok(r"
        const out=[], original=String.prototype[Symbol.iterator];
        Object.defineProperty(String.prototype,Symbol.iterator,{get:function(){'use strict';out.push(typeof this);return original}});
        out.push(Array.from(Iterator.from('a')).join(''));
        out.push(Array.from(Iterator.from(new String('b'))).join(''));
        const i=new Proxy({next(){return {done:true}}},{getPrototypeOf(t){out.push('proto');return Reflect.getPrototypeOf(t)}});
        out.push(Iterator.from(i)!==i);
        try{Iterator.from(new Proxy({next(){}},{getPrototypeOf(){throw 42}}))}catch(e){out.push(e)}
        out.join('|')
    "),
        "string|a|object|b|proto|true|42"
    );
}

#[test]
fn reflect_missing_property_key_is_undefined_and_present_new_target_is_checked() {
    assert_eq!(
        ok(r"
        const o={undefined:17};
        const log=[Reflect.get(o),Reflect.has(o),Reflect.getOwnPropertyDescriptor(o).value,
            Reflect.set(o),Object.hasOwn(o,'undefined'),o.undefined===undefined,
            Reflect.deleteProperty(o),Reflect.has(o)];
        const seen=[];
        const proxy=new Proxy({},{
            get(t,k){seen.push(k);return 3},
            has(t,k){seen.push(k);return false},
            set(t,k,v){seen.push(k,typeof v);return true},
            deleteProperty(t,k){seen.push(k);return true}
        });
        Reflect.get(proxy);Reflect.has(proxy);Reflect.set(proxy);Reflect.deleteProperty(proxy);
        log.push(seen.join('/'));
        function C(){this.target=new.target}
        log.push(Reflect.construct(C,[]).target===C);
        let reads=0;const args={get length(){reads++;return 0}};
        try {Reflect.construct(C,args,undefined);log.push('bad')} catch(e) {log.push(e.name)}
        try {Reflect.construct(1,args);log.push('bad')} catch(e) {log.push(e.name)}
        log.push(reads);
        log.join('|')
    "),
        "17|true|17|true|true|true|true|false|undefined/undefined/undefined/undefined/undefined|true|TypeError|TypeError|0"
    );
}

#[test]
fn dynamic_functions_have_an_anonymous_metadata_name_but_no_self_binding() {
    assert_eq!(
        ok(r#"
        const results=[];
        const f=Function('return typeof anonymous');
        const g=Function('return ()=>typeof anonymous');
        const h=Function('return function(){eval("");return typeof anonymous}');
        results.push(f.name,f(),g()(),h()(),f.toString().startsWith('function anonymous('));
        globalThis.anonymous=17;
        results.push(f(),g()(),h()(),new Function('return anonymous')());
        const p=Function('anonymous','return anonymous');results.push(p(21),p.name);
        delete globalThis.anonymous;
        results.push((function anonymous(){return typeof anonymous})());
        results.join('|')
    "#),
        "anonymous|undefined|undefined|undefined|true|number|number|number|17|21|anonymous|function"
    );
}

#[test]
fn dynamic_function_parameter_and_body_regions_cannot_consume_delimiters() {
    assert_eq!(
        ok(r"
        const log=[];
        for (const [params,body] of [
          ['/*','*/) {'],
          ['//',') {'],
          ['a = `','` ) {'],
          [') { var x = function (','} '],
          ['x = function (','}) {'],
          ['x','return x; /*'],
        ]) {
          try {Function(params,body);log.push('bad')}catch(e){log.push(e.name)}
        }
        log.push(Function('x = (() => 3)()', 'return x')());
        log.push(Function('π', 'return π + 1')(7));
        log.push(Function('x = '+JSON.stringify(String.fromCharCode(0xd800)), 'return x.charCodeAt(0)')());
        log.join('|')
    "),
        "SyntaxError|SyntaxError|SyntaxError|SyntaxError|SyntaxError|SyntaxError|3|8|55296"
    );
}

#[test]
fn sloppy_contextual_formal_parameters_are_distinct_from_strict_parameters() {
    assert_eq!(
        ok(r"
        const log=[((...let)=>let.join())(1,2), ((...yield)=>yield[0])(3),
            ((...eval)=>eval[0])(4), Function('let','return let')(5),
            (function(...let){return let[0]})(6)];
        for(const name of ['let','yield','eval']){
            try{eval(`'use strict'; (function(...${name}){})`);log.push('bad')}catch(e){log.push(e.name)}
        }
        log.join('|')
    "),
        "1,2|3|4|5|6|SyntaxError|SyntaxError|SyntaxError"
    );
}

#[test]
fn set_operations_use_live_serials_or_the_initial_difference_snapshot() {
    assert_eq!(
        ok(r"
        const out=[];
        let set=new Set([1,2,3]),seen=[];
        const other={size:100,has(v){seen.push(v);if(v===1){set.delete(2);set.add(4)}return true},keys(){throw 42}};
        out.push(Array.from(set.intersection(other)).join('/'),seen.join('/'));
        set=new Set([1,2,3]);seen=[];out.push(set.isSubsetOf(other),seen.join('/'));
        set=new Set([1,2,3]);seen=[];out.push(set.isDisjointFrom({size:100,has(v){
            seen.push(v);if(v===1){set.delete(2);set.add(4)}return false},keys(){throw 42}}),seen.join('/'));
        set=new Set([1,2,3]);seen=[];
        const result=set.difference({size:100,has(v){seen.push(v);if(v===1){set.clear();set.add(9)}return v===2},keys(){throw 42}});
        out.push(Array.from(result).join('/'),seen.join('/'),Array.from(set).join('/'));
        const Saved=Set;globalThis.Set=function(){throw 42};
        out.push(Object.getPrototypeOf(result.union(new Saved([2])))===Saved.prototype);
        out.join('|')
    "),
        "1/3/4|1/3/4|true|1/3/4|true|1/3/4|1/3|1/2/3|9|true"
    );
}

#[test]
fn revoked_new_target_prototype_getter_cannot_fall_back_for_native_errors() {
    assert_eq!(
        ok(r"
        const out=[];
        for(const C of [Error,EvalError,RangeError,ReferenceError,SyntaxError,TypeError,URIError]){
            let reads=0;const rev=Proxy.revocable(function(){},{get(t,k,r){if(k==='prototype'){reads++;rev.revoke();return undefined}return Reflect.get(t,k,r)}});
            try { Reflect.construct(C,[],rev.proxy);out.push('bad') }catch(e){out.push(e.name)}
            out.push(reads);
        }
        out.join('|')
    "),
        "TypeError|1|TypeError|1|TypeError|1|TypeError|1|TypeError|1|TypeError|1|TypeError|1"
    );
}

#[test]
fn native_capture_stack_trace_uses_real_frames_and_lazy_own_stack_accessors() {
    assert_eq!(
        ok(r"
        const out=[];
        function inner(){const o={name:'Before',message:'first'};Error.captureStackTrace(o);return o}
        function outer(){return inner()}
        const o=outer();o.name='After';o.message='changed';
        const desc=Object.getOwnPropertyDescriptor(o,'stack');
        out.push(Error.captureStackTrace.name,Error.captureStackTrace.length,
            Function.prototype.toString.call(Error.captureStackTrace).includes('[native code]'),
            typeof desc.get,typeof desc.set,desc.enumerable,desc.configurable);
        out.push(o.stack.startsWith('After: changed'),o.stack.includes('at inner'),o.stack.includes('at outer'));
        o.name='Later';out.push(o.stack.startsWith('After: changed'));
        o.stack=42;out.push(o.stack,desc.get.call({})===undefined);
        function skip(){const o={};Error.captureStackTrace(o,skip);return o.stack}
        function caller(){return skip()}
        const filtered=caller();out.push(!filtered.includes('at skip'),filtered.includes('at caller'));
        const absent={};Error.captureStackTrace(absent,function notLive(){});out.push(absent.stack);
        for(const value of [null,1,Object.preventExtensions({})]){
            try {Error.captureStackTrace(value);out.push('bad')}catch(e){out.push(e.name)}
        }
        try{new Error.captureStackTrace({});out.push('bad')}catch(e){out.push(e.name)}
        out.join('|')
    "),
        "captureStackTrace|2|true|function|function|false|true|true|true|true|true|42|true|true|true|Error|TypeError|TypeError|TypeError|TypeError"
    );
}
