use crate::{CompiledScript, JsValue, RuntimeLimits};
use render_html::parse_document;

use super::JsRuntime;

#[test]
fn parsed_template_sites_are_cached_and_frozen_in_each_realm() {
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    let outcome = runtime
        .execute(
            &mut dom,
            r"
        function identity(s) { return s; }
        function make() { return function(x) { return identity`a${x}b`; }; }
        var left = make(), right = make();
        var first = left(1), second = right(2);
        var other = identity`a${3}b`;
        function check(obj, key, enumerable) {
            var d = Object.getOwnPropertyDescriptor(obj, key);
            return !!d && !d.writable && !d.configurable && d.enumerable === enumerable;
        }
        function strictWrite() {
            'use strict';
            try { first[0] = 'x'; return false; } catch(e) { return e instanceof TypeError; }
        }
        [
            first === second, first.raw === second.raw, first !== other,
            Object.isFrozen(first), Object.isFrozen(first.raw),
            check(first, '0', true), check(first.raw, '0', true),
            check(first, 'length', false), check(first.raw, 'length', false),
            check(first, 'raw', false), strictWrite(),
            !Reflect.deleteProperty(first, '0'), !Reflect.set(first.raw, '0', 'x'),
            first[0] === 'a', first[1] === 'b', first.length === 2,
            eval('identity`x`') !== eval('identity`x`')
        ].every(Boolean);
    ",
        )
        .unwrap();
    assert_eq!(outcome.value, JsValue::Boolean(true));

    // Reexecuting the same compiled syntax preserves identity, but compiling
    // identical text twice is a different parse node.
    let one = CompiledScript::compile("identity`repeated`", &RuntimeLimits::default()).unwrap();
    let two = CompiledScript::compile("identity`repeated`", &RuntimeLimits::default()).unwrap();
    let a = runtime.execute_compiled(&mut dom, &one).unwrap().value;
    let b = runtime.execute_compiled(&mut dom, &one).unwrap().value;
    let c = runtime.execute_compiled(&mut dom, &two).unwrap().value;
    assert_eq!(a, b);
    assert_ne!(a, c);
}

#[test]
fn template_map_roots_the_raw_and_cooked_objects_without_script_references() {
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            r"
        function remember(strings) { return strings; }
        function getStrings() { return remember`alpha${1}omega`; }
    ",
        )
        .unwrap();
    let a = runtime.execute(&mut dom, "getStrings()").unwrap().value;
    let JsValue::Object(id) = a else {
        panic!("template is not an object")
    };
    let junk = runtime.realm.create_object(None);
    runtime.collect_garbage();
    assert!(runtime.realm.object(junk).is_none());
    assert!(runtime.realm.object(id).is_some());
    let b = runtime.execute(&mut dom, "getStrings()").unwrap().value;
    assert_eq!(a, b);
    assert_eq!(
        runtime
            .execute(
                &mut dom,
                "Object.isFrozen(getStrings().raw) && getStrings().raw.join('|') === 'alpha|omega';"
            )
            .unwrap()
            .value,
        JsValue::Boolean(true)
    );
    assert_eq!(runtime.transient_roots, [] as [crate::ObjectId; 0]);
    // Unlike a still-reachable function's site, an eval parse node that has
    // finished and was not captured cannot execute again. Reclaim its array
    // and raw data unless a real JS reference still keeps them alive.
    let discarded = runtime
        .execute(&mut dom, "eval('remember`discarded`')")
        .unwrap()
        .value;
    let JsValue::Object(discarded) = discarded else {
        panic!("template is not an object")
    };
    runtime.collect_garbage();
    assert!(runtime.realm.object(discarded).is_none());
    assert!(runtime.realm.object(id).is_some());
    let kept = runtime
        .execute(&mut dom, "var kept = eval('remember`kept`'); kept")
        .unwrap()
        .value;
    let JsValue::Object(kept) = kept else {
        panic!("template is not an object")
    };
    runtime.collect_garbage();
    assert!(runtime.realm.object(kept).is_some());
}

#[test]
fn invalid_template_escapes_are_undefined_when_tagged_and_early_errors_otherwise() {
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    let outcome = runtime
        .execute(
            &mut dom,
            r"
        'use strict';
        function identity(s) { return s; }
        var a = identity`bad\xG${1}ok\u0041${2}\8`;
        var b = identity`\u{110000}`;
        var c = identity`\u{Z}`;
        var d = identity`\01`;
        var e = identity`\0`;
        a.length === 3 && a[0] === undefined && a[1] === 'okA' && a[2] === undefined &&
        a.raw[0] === 'bad\\xG' && a.raw[1] === 'ok\\u0041' && a.raw[2] === '\\8' &&
        b[0] === undefined && b.raw[0] === '\\u{110000}' &&
        c[0] === undefined && c.raw[0] === '\\u{Z}' &&
        d[0] === undefined && d.raw[0] === '\\01' && e[0].charCodeAt(0) === 0;
    ",
        )
        .unwrap();
    assert_eq!(outcome.value, JsValue::Boolean(true));
    for source in [r"`\xG`", r"`\8`", r"`\01`", r"`\u{110000}`"] {
        assert!(
            CompiledScript::compile(source, &RuntimeLimits::default()).is_err(),
            "{source}"
        );
    }
    let normalized = runtime
        .execute(
            &mut dom,
            "var nl = identity`a\r\nb\rc`; nl[0] === 'a\\nb\\nc' && nl.raw[0] === 'a\\nb\\nc';",
        )
        .unwrap();
    assert_eq!(normalized.value, JsValue::Boolean(true));
}

#[test]
fn tagged_templates_bind_inside_new_and_survive_generator_resumption() {
    let mut dom = parse_document("<body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    let result = runtime
        .execute(
            &mut dom,
            r"
        function Constructor(x) { this.value = x; }
        function tag(s) { return Constructor; }
        var a = new tag`a`;
        var b = new tag`b`(42);
        function identity(s, value) { return [s, value]; }
        function* gen() { return identity`x${yield 5}y`; }
        var g1 = gen(), g2 = gen();
        var y1 = g1.next(), y2 = g2.next();
        var r1 = g1.next(10), r2 = g2.next(20);
        a instanceof Constructor && a.value === undefined &&
        b instanceof Constructor && b.value === 42 &&
        y1.value === 5 && y2.value === 5 && r1.done && r2.done &&
        r1.value[0] === r2.value[0] && r1.value[1] === 10 && r2.value[1] === 20;
    ",
        )
        .unwrap();
    assert_eq!(result.value, JsValue::Boolean(true));
}
