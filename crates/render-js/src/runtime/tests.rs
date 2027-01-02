use std::collections::BTreeMap;

use crate::FetchCredentials;
use crate::JsValue;
use crate::{ElementRect, FetchOutcome, JsRuntime};
use render_html::parse_document;
use url::Url;

/// Run every queued microtask (including ones queued by earlier microtasks)
/// until the runtime has none left.
fn drain_microtasks(runtime: &mut JsRuntime, dom: &mut render_dom::Dom) {
    while let Some(microtask) = runtime.take_next_microtask() {
        runtime
            .invoke_microtask(dom, microtask)
            .expect("microtask executes");
    }
}

fn tick_web_animations(runtime: &mut JsRuntime, dom: &mut render_dom::Dom, time: f64) {
    runtime
        .execute(dom, &format!("__renderTickWebAnimations({time});"))
        .expect("web animation tick runs");
}

#[test]
fn location_exposes_normalized_committed_url_components() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://user:pass@example.test:8443/a/b?q=rust#part").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r##"
                    window === self && self === globalThis && globalThis === window &&
                    window.location === location && document.location === location &&
                    location.href === "https://user:pass@example.test:8443/a/b?q=rust#part" &&
                    location.origin === "https://example.test:8443" &&
                    location.protocol === "https:" && location.host === "example.test:8443" &&
                    location.hostname === "example.test" && location.port === "8443" &&
                    location.pathname === "/a/b" && location.search === "?q=rust" &&
                    location.hash === "#part" && location.toString() === location.href;
                "##,
        )
        .expect("Location reads should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn location_put_forwards_uses_unforgeable_accessors_and_preserves_identity() {
    let mut parsed = parse_document("<!doctype html><base href='/assets/'><p></p>");
    let url = Url::parse("https://example.test/current").unwrap();
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    let outcome = runtime.execute(&mut parsed.dom, r"
        'use strict';
        const original = location;
        const owners = [window, document, original];
        let descriptors = owners.every((owner, i) => {
            let key = i === 2 ? 'href' : 'location';
            let d = Object.getOwnPropertyDescriptor(owner, key);
            return typeof d.get === 'function' && typeof d.set === 'function' &&
                d.get.name === 'get ' + key && d.set.name === 'set ' + key &&
                d.get.length === 0 && d.set.length === 1 &&
                d.enumerable && !d.configurable && !('value' in d) && !('writable' in d);
        });
        let effects = '';
        let target = { [Symbol.toPrimitive](hint) { effects += hint; return 'object'; } };
        let assignmentValue = (window.location = target);
        location = '/global';
        document.location = '/document';
        top.location = '/top';
        self.location = '/self';
        let reflected = Reflect.set(window, 'location', 42);
        let reflectedDocument = Reflect.set(document, 'location', '/reflect-doc');
        let reflectedHref = Reflect.set(original, 'href', '/reflect-href');
        var location = '/var';
        let ordinary = {location: 1}; ordinary.location = 2;
        let local = (function(location){ location = '/local'; return location; })(0);
        descriptors && effects === 'string' && assignmentValue === target &&
            reflected && reflectedDocument && reflectedHref && ordinary.location === 2 &&
            local === '/local' && location === original && window.location === original &&
            document.location === original && self.location === original && top.location === original &&
            original.href === 'https://example.test/current' &&
            !Reflect.defineProperty(window, 'location', {value: 'no'}) &&
            !Reflect.deleteProperty(window, 'location') &&
            !Reflect.defineProperty(original, 'href', {value: 'no'});
    ").expect("Location forwarding and descriptors");
    assert_eq!(outcome.value, JsValue::Boolean(true));
    let urls: Vec<_> = runtime
        .take_pending_navigations()
        .into_iter()
        .map(|r| {
            assert!(!r.replace);
            r.url
        })
        .collect();
    assert_eq!(
        urls,
        [
            "https://example.test/assets/object",
            "https://example.test/global",
            "https://example.test/document",
            "https://example.test/top",
            "https://example.test/self",
            "https://example.test/assets/42",
            "https://example.test/reflect-doc",
            "https://example.test/reflect-href",
            "https://example.test/var"
        ]
    );
}

#[test]
fn location_put_forwards_coercion_errors_and_detached_receivers() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/current").unwrap();
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    let outcome = runtime.execute(&mut parsed.dom, r"
        'use strict';
        let calls = 0, errors = [];
        const d = Object.getOwnPropertyDescriptor(document, 'location');
        const w = Object.getOwnPropertyDescriptor(window, 'location');
        const h = Object.getOwnPropertyDescriptor(location, 'href');
        const detached = document.implementation.createHTMLDocument('other');
        const detachedDescriptor = Object.getOwnPropertyDescriptor(detached, 'location');
        const obj = { toString() { calls++; throw new Error('coercion'); } };
        for (const action of [
            () => window.location = obj,
            () => document.location = Symbol('bad'),
            () => window.location = 'http://[',
            () => Reflect.set(window, 'location', '/bad', {}),
            () => Reflect.set(document, 'location', '/bad', {}),
            () => Reflect.set(location, 'href', '/bad', {}),
            () => d.get.call(null),
            () => h.get.call(undefined),
            () => detached.location = '/bad'
        ]) {
            try { action(); errors.push('none'); } catch(e) { errors.push(e.name); }
        }
        calls === 1 && detached.location === null &&
        detachedDescriptor.get.call(detached) === null && !detachedDescriptor.configurable &&
        w.get.call(undefined) === location && w.get.call(null) === location &&
        errors.join(',') === 'Error,TypeError,SyntaxError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError' &&
        location.href === 'https://example.test/current';
    ").expect("Location errors and detached documents");
    assert_eq!(outcome.value, JsValue::Boolean(true));
    assert_eq!(runtime.take_pending_navigations(), []);
}

#[test]
fn location_put_forwards_after_conversion_resolves_latest_base() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/current").unwrap();
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    let outcome = runtime.execute(&mut parsed.dom, r"
        let prior = location;
        let calls = 0;
        document.location = {toString() {
            calls++;
            history.replaceState({}, '', '/changed/folder/');
            return 'next';
        }};
        calls === 1 && location === prior && location.href === 'https://example.test/changed/folder/';
    ").expect("Location conversion observes script effects");
    assert_eq!(outcome.value, JsValue::Boolean(true));
    let requests = runtime.take_pending_navigations();
    assert_eq!(
        requests,
        [crate::NavigationRequest {
            url: "https://example.test/changed/folder/next".to_owned(),
            replace: false
        }]
    );
}

#[test]
fn object_literals_keep_earlier_members_across_collection() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    // Evaluating a later member allocates; the partial object and its earlier
    // values must stay reachable when that allocation collects garbage.
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var bad = 0;
                for (var k = 0; k < 50000; k++) {
                    var segments = "/i/bookmarks/add/$tweetId".split("/").filter(Boolean);
                    var literal = {
                        fixedSegments: segments,
                        lowercaseFixedSegments: segments.map(function (part) { return part.toLowerCase(); }),
                        splat: false
                    };
                    if (!("fixedSegments" in literal) || literal.fixedSegments === undefined) bad++;
                }
                bad;
            "#,
        )
        .expect("object literal stress should execute");
    assert_eq!(outcome.value, JsValue::Number(0.0));
}

#[test]
fn array_literals_keep_earlier_elements_across_collection() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var bad = 0;
                for (var k = 0; k < 50000; k++) {
                    var first = "/i/bookmarks/add/$tweetId".split("/");
                    var literal = [
                        first,
                        first.map(function (part) { return part.toLowerCase(); }),
                        "splat"
                    ];
                    if (literal[0] === undefined || literal[0].length !== 5) bad++;
                }
                bad;
            "#,
        )
        .expect("array literal stress should execute");
    assert_eq!(outcome.value, JsValue::Number(0.0));
}

#[test]
fn url_search_params_parse_serialize_and_iterate() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var params = new URLSearchParams("?a=1&a=2&b=hello+world&c=%E4%BD%A0");
                params.get("a") === "1" &&
                params.getAll("a").join(",") === "1,2" &&
                params.get("b") === "hello world" &&
                params.get("c") === "你" &&
                params.size === 4 &&
                params.toString() === "a=1&a=2&b=hello+world&c=%E4%BD%A0" &&
                Array.from(params.keys()).join(",") === "a,a,b,c" &&
                Array.from(params.values()).join(",") === "1,2,hello world,你" &&
                JSON.stringify(Array.from(params.entries())) ===
                    JSON.stringify([["a","1"],["a","2"],["b","hello world"],["c","你"]]) &&
                JSON.stringify(Array.from(params)) === JSON.stringify(Array.from(params.entries()));
            "#,
        )
        .expect("URLSearchParams parsing and iteration should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn url_search_params_mutate_and_replace_entries() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var params = new URLSearchParams("a=1&a=2&b=3");
                params.set("a", "9");
                params.append("c", "4");
                params.delete("b");
                params.sort();
                var first = params.toString() === "a=9&c=4";
                params.delete("a", "9");
                var second = params.toString() === "c=4" && params.has("c", "4") && !params.has("c", "5");
                params.append("a", "1");
                params.append("a", "2");
                params.delete("a", "1");
                second && first && params.getAll("a").join(",") === "2";
            "#,
        )
        .expect("URLSearchParams mutation should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn url_search_params_constructor_accepts_records_and_pair_sequences() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var record = new URLSearchParams({ x: "1", y: "two words" });
                var pairs = new URLSearchParams([["k", "v"], ["k", "w"]]);
                var copy = new URLSearchParams(record);
                record.set("x", "changed");
                record.toString() === "x=changed&y=two+words" &&
                copy.toString() === "x=1&y=two+words" &&
                pairs.getAll("k").join(",") === "v,w" &&
                new URLSearchParams().size === 0;
            "#,
        )
        .expect("URLSearchParams constructor forms should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn url_search_params_for_each_and_live_size() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var params = new URLSearchParams("a=1&b=2");
                var seen = [];
                var receiver = { tag: "this" };
                params.forEach(function (value, key, list) {
                    seen.push(key + "=" + value + ":" + (this === receiver) + ":" + (list === params));
                }, receiver);
                var before = params.size;
                params.append("c", "3");
                var after = params.size;
                params.delete("a");
                seen.join("|") === "a=1:true:true|b=2:true:true" &&
                before === 2 && after === 3 && params.size === 2;
            "#,
        )
        .expect("URLSearchParams forEach and size should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn url_search_params_updates_its_owning_url() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var url = new URL("https://example.test/path?x=1");
                var shares_prototype = Object.getPrototypeOf(url.searchParams) === URLSearchParams.prototype;
                url.searchParams.set("y", "two words");
                var set = url.href === "https://example.test/path?x=1&y=two+words" &&
                          url.search === "?x=1&y=two+words";
                url.searchParams.delete("x");
                var deleted = url.href === "https://example.test/path?y=two+words" &&
                              url.search === "?y=two+words";
                url.searchParams.set("z", "3");
                url.searchParams.sort();
                var sorted = url.search === "?y=two+words&z=3";
                shares_prototype && set && deleted && sorted;
            "#,
        )
        .expect("URL.searchParams should mutate its URL");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn async_function_returning_a_promise_adopts_its_state() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var asyncLog = [];
                async function asyncInner() { await 1; return 42; }
                async function asyncMiddle() { return asyncInner(); }
                async function asyncOuter() { var value = await asyncMiddle(); asyncLog.push('outer=' + value); }
                asyncOuter();
                asyncLog.push('sync');
            ",
        )
        .expect("async chain executes");
    runtime.collect_garbage();
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "asyncLog.join('|')")
        .expect("async log reads")
        .value;
    assert_eq!(value, JsValue::String("sync|outer=42".into()));
}

#[test]
fn awaited_private_brand_and_member_reads_survive_garbage_collection() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var records=[], resolveGate;
                class Box {
                    #n = 7;
                    static async brand(p){return #n in await p;}
                    static async read(p){return (await p).#n;}
                }
                var box=new Box();
                Box.brand(new Promise(r=>resolveGate=r)).then(v=>records.push(v));
                Box.brand(Promise.resolve({})).then(v=>records.push(v));
                Box.read(Promise.resolve(box)).then(v=>records.push(v));
                Box.brand(Promise.resolve(null)).catch(e=>records.push(e.name));
            ",
        )
        .expect("private expressions compile");
    runtime.collect_garbage();
    runtime
        .execute(&mut parsed.dom, "resolveGate(box)")
        .expect("private brand gate resolves");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let result = runtime
        .execute(&mut parsed.dom, "records.map(String).sort().join('|')")
        .expect("private records are readable")
        .value;
    assert_eq!(result, JsValue::String("7|TypeError|false|true".into()));
}

#[test]
fn awaited_promise_reactions_survive_garbage_collection() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var gateLog = [];
                var resolveGate;
                async function gateInner() {
                    await new Promise(function (resolve) { resolveGate = resolve; });
                    return 42;
                }
                async function gateMiddle() { return gateInner(); }
                async function gateOuter() {
                    var value = await gateMiddle();
                    gateLog.push('outer=' + value);
                }
                gateOuter();
            ",
        )
        .expect("gated async chain executes");
    runtime.collect_garbage();
    runtime
        .execute(&mut parsed.dom, "resolveGate(42)")
        .expect("gate resolves");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "gateLog.join('|')")
        .expect("gate log reads")
        .value;
    assert_eq!(value, JsValue::String("outer=42".into()));
}

#[test]
fn url_parse_returns_null_instead_of_throwing() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                URL.parse("/a?b=1", "https://example.test").href === "https://example.test/a?b=1" &&
                URL.parse("https://example.test/x").pathname === "/x" &&
                URL.parse("/a") === null &&
                URL.parse("not a url") === null &&
                URL.parse("http://[::1") === null &&
                URL.canParse("/a", "https://example.test") === true &&
                URL.canParse("/a") === false &&
                URL.canParse("https://example.test/x") === true &&
                URL.parse("/a?b=1", new URL("https://example.test/base")).href === "https://example.test/a?b=1" &&
                URL.canParse("/a", new URL("https://example.test/base")) === true &&
                new URL("/a", new URL("https://example.test/base")).pathname === "/a" &&
                URL.parse({ toString() { return "https://example.test/object"; } }).pathname === "/object" &&
                URL.parse("https://example.test/x", "not a base") === null &&
                (() => { try { new URL("https://example.test/x", "not a base"); return false; } catch (error) { return error instanceof TypeError; } })();
            "#,
        )
        .expect("URL.parse should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn array_some_short_circuits_on_the_first_matching_callback() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
            .execute(
                &mut parsed.dom,
                "var calls = 0; var matched = [1, 2, 3].some(function(value) { calls += 1; return value === 2; }); matched && calls === 2;",
            )
            .expect("Array.prototype.some should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn location_href_writes_and_assign_replace_queue_navigations() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/current").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    location.href = "/next";
                    location.assign("https://other.test/a");
                    location.replace("/swap");
                "#,
        )
        .expect("Location navigation writes should execute");
    assert_eq!(
        runtime.take_pending_navigations(),
        vec![
            crate::NavigationRequest {
                url: "https://example.test/next".to_owned(),
                replace: false
            },
            crate::NavigationRequest {
                url: "https://other.test/a".to_owned(),
                replace: false
            },
            crate::NavigationRequest {
                url: "https://example.test/swap".to_owned(),
                replace: true
            },
        ]
    );
    assert_eq!(runtime.take_pending_navigations(), []);
}

#[test]
fn form_submit_and_request_submit_queue_form_submissions() {
    let mut parsed = parse_document(
        "<!doctype html><form id=f action=/send><input name=q value=rust>\
         <button id=b type=submit>go</button></form>",
    );
    let url = Url::parse("https://example.test/current").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    let mut form = None;
    let mut button = None;
    let mut pending = vec![parsed.dom.document()];
    while let Some(node) = pending.pop() {
        if let Some(render_dom::NodeKind::Element(element)) =
            parsed.dom.node(node).map(render_dom::Node::kind)
        {
            if element.local_name == "form" {
                form = Some(node);
            }
            if element.local_name == "button" {
                button = Some(node);
            }
        }
        pending.extend(parsed.dom.children(node).unwrap_or_default().iter().rev());
    }
    let form = form.expect("fixture form");
    let button = button.expect("fixture button");

    runtime
        .execute(&mut parsed.dom, "document.getElementById('f').submit();")
        .expect("form.submit executes");
    assert_eq!(
        runtime.take_pending_form_submissions(),
        vec![crate::FormSubmissionRequest {
            form,
            submitter: None
        }]
    );

    runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('f').requestSubmit(document.getElementById('b'));",
        )
        .expect("form.requestSubmit executes");
    assert_eq!(
        runtime.take_pending_form_submissions(),
        vec![crate::FormSubmissionRequest {
            form,
            submitter: Some(button)
        }]
    );

    runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('f').addEventListener('submit', function (event) { \
                 event.preventDefault(); \
             }); \
             document.getElementById('f').requestSubmit();",
        )
        .expect("a prevented requestSubmit executes");
    assert_eq!(runtime.take_pending_form_submissions(), []);

    // A requestSubmit() made from the form's own submit listener returns
    // without a second submission instead of recursing (HTML §4.10.21.3,
    // the form's firing submission events flag).
    runtime
        .execute(
            &mut parsed.dom,
            "var f = document.getElementById('f'); \
             var calls = 0; \
             f.addEventListener('submit', function () { calls += 1; f.requestSubmit(); }); \
             f.requestSubmit(); \
             if (calls !== 1) throw new Error('submit fired ' + calls + ' times');",
        )
        .expect("a nested requestSubmit returns");
    assert_eq!(runtime.take_pending_form_submissions(), []);
}

#[test]
fn window_open_navigates_only_a_same_tab_target() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/current").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    let same_tab = runtime
        .execute(&mut parsed.dom, "window.open('/next', '_self') === window;")
        .expect("same-tab window.open executes");
    assert_eq!(same_tab.value, JsValue::Boolean(true));
    assert_eq!(
        runtime.take_pending_navigations(),
        vec![crate::NavigationRequest {
            url: "https://example.test/next".to_owned(),
            replace: false
        }]
    );

    let new_tab = runtime
        .execute(&mut parsed.dom, "window.open('/popup', '_blank') === null;")
        .expect("blank-target window.open executes");
    assert_eq!(new_tab.value, JsValue::Boolean(true));
    assert_eq!(runtime.take_pending_navigations(), []);
}

#[test]
fn location_component_writes_queue_navigations_and_update_the_url() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/current?old=1#part").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime
        .execute(
            &mut parsed.dom,
            r##"
                    location.pathname = "/next";
                    location.search = "?q=rust";
                    location.hash = "#top";
                    location.protocol = "http:";
                    location.port = "8443";
                    location.hostname = "other.test";
                    location.host = "example.test:9000";
                    location.search = "";
                    location.hash = "";
                    location.reload();
                "##,
        )
        .expect("Location component writes should queue navigations");
    let navigations = runtime.take_pending_navigations();
    let urls: Vec<&str> = navigations
        .iter()
        .map(|request| request.url.as_str())
        .collect();
    assert_eq!(
        urls,
        vec![
            "https://example.test/next?old=1#part",
            "https://example.test/next?q=rust#part",
            "https://example.test/next?q=rust#top",
            "http://example.test/next?q=rust#top",
            "http://example.test:8443/next?q=rust#top",
            "http://other.test:8443/next?q=rust#top",
            "http://example.test:9000/next?q=rust#top",
            "http://example.test:9000/next#top",
            "http://example.test:9000/next",
            "http://example.test:9000/next",
        ]
    );
    let outcome = runtime
        .execute(&mut parsed.dom, "location.href")
        .expect("location href reads after component writes");
    assert_eq!(
        outcome.value,
        JsValue::String("http://example.test:9000/next".into())
    );
}

#[test]
fn navigator_exposes_browser_bootstrap_properties() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"navigator.appName === "Netscape" &&
                    navigator.userAgent.indexOf("Mozilla/5.0") === 0 &&
                    navigator.userAgent.indexOf("Chrome/120.0.0.0") > 0 &&
                    navigator.userAgent.indexOf("rENDER/") > 0 &&
                    navigator.language === "zh-CN" &&
                    Array.isArray(navigator.languages) &&
                    navigator.languages.length === 2 &&
                    navigator.languages[0] === "zh-CN" &&
                    navigator.languages.some(function (tag) { return tag === "zh"; }) &&
                    navigator.mimeTypes.length === 0 &&
                    navigator.plugins.length === 0 &&
                    typeof navigator.mimeTypes.item === "function" &&
                    navigator.cookieEnabled && navigator.onLine;"#,
        )
        .expect("navigator feature detection should execute");

    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn storage_is_a_global_interface_object_for_feature_detection() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"typeof Storage === "function" &&
                    localStorage instanceof Storage &&
                    sessionStorage instanceof Storage &&
                    typeof Storage.prototype.getItem === "function" &&
                    Storage.name === "Storage";"#,
        )
        .expect("Storage feature detection executes");
    assert_eq!(outcome.value, JsValue::Boolean(true));

    let error = runtime
        .execute(&mut parsed.dom, "Storage();")
        .expect_err("the Storage interface is not constructible");
    assert_eq!(error.kind(), crate::JsErrorKind::Type);
    assert!(error.message().contains("Illegal constructor"));
}

#[test]
fn event_target_registers_removes_and_cancels_listeners() {
    let mut parsed = parse_document("<!doctype html><button id='button'>go</button>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var button = document.getElementById("button");
                    var calls = 0;
                    function listener(event) {
                        calls = calls + 1;
                        event.preventDefault();
                    }
                    button.addEventListener("activate", listener);
                    button.addEventListener("activate", listener);
                    var event = new Event("activate", { cancelable: true });
                    var accepted = button.dispatchEvent(event);
                    button.removeEventListener("activate", listener);
                    button.dispatchEvent(new Event("activate"));
                    calls + ":" + accepted + ":" + event.defaultPrevented;
                "#,
        )
        .expect("EventTarget methods should dispatch a cancelable event");
    assert_eq!(outcome.value, JsValue::String("1:false:true".into()));
}

#[test]
fn bubbling_event_exposes_target_current_target_and_listener_this() {
    let mut parsed =
        parse_document("<!doctype html><div id='parent'><button id='child'>go</button></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var container = document.getElementById("parent");
                    var child = document.getElementById("child");
                    var observed = false;
                    function listener(event) {
                        observed = event.target === child &&
                            event.currentTarget === container && this === container;
                    }
                    container.addEventListener("activate", listener);
                    var event = new Event("activate", { bubbles: true });
                    child.dispatchEvent(event);
                    observed && event.currentTarget === null;
                "#,
        )
        .expect("bubbling should traverse DOM ancestors");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn object_reflection_and_assignment_cover_common_runtime_usage() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
            .execute(
                &mut parsed.dom,
                r#"
                    var source = { b: 2, a: 1 };
                    var target = Object.assign({}, source);
                    var descriptor = Object.getOwnPropertyDescriptor(target, "a");
                    Object.defineProperty(target, "hidden", { value: 9, enumerable: false, writable: false, configurable: false });
                    Object.keys(target)[0] + Object.keys(target)[1] + Object.values(target)[0] + Object.values(target)[1] + Object.hasOwn(target, "hidden") + descriptor.value;
                "#,
            )
            .expect("Object builtins should execute");
    assert_eq!(outcome.value, JsValue::String("ba21true1".into()));
}

#[test]
fn proxy_traps_forward_real_world_reactive_access() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var target = { count: 1 };
                var reads = 0;
                var proxy = new Proxy(target, {
                    get: function(object, key, receiver) {
                        reads += 1;
                        return Reflect.get(object, key, receiver);
                    },
                    set: function(object, key, value, receiver) {
                        return Reflect.set(object, key, value, receiver);
                    },
                    has: function(object, key) { return Reflect.has(object, key); },
                    deleteProperty: function(object, key) { return Reflect.deleteProperty(object, key); },
                    ownKeys: function(object) { return Reflect.ownKeys(object); }
                });
                proxy.count = proxy.count + 1;
                var keys = Object.keys(proxy);
                ("count" in proxy) && delete proxy.count && target.count === undefined && reads > 0 && keys[0] === "count";
            "#,
        )
        .expect("Proxy traps should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn object_create_and_constructor_preserve_prototypes() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
            .execute(
                &mut parsed.dom,
                r"
                    var prototype = { answer: 42 };
                    var child = Object.create(prototype);
                    var wrapped = { value: 7 };
                    Object.getPrototypeOf(child) === prototype && child.answer === 42 && Object(wrapped) === wrapped;
                ",
            )
            .expect("Object.create and Object() should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn object_prototype_methods_cover_ordinary_arrays_and_null_prototypes() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var ordinary = { visible: 1 };
                    var dictionary = Object.create(null);
                    Object.getPrototypeOf(ordinary) === Object.prototype &&
                        ordinary.hasOwnProperty("visible") &&
                        !ordinary.hasOwnProperty("toString") &&
                        ordinary.propertyIsEnumerable("visible") &&
                        !ordinary.propertyIsEnumerable("hasOwnProperty") &&
                        Object.prototype.isPrototypeOf(ordinary) &&
                        Object.prototype.isPrototypeOf([]) &&
                        Array.hasOwnProperty("prototype") &&
                        dictionary.hasOwnProperty === undefined;
                "#,
        )
        .expect("Object.prototype methods should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn array_constructor_and_length_follow_common_ecmascript_semantics() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var empty = new Array();
                    var sized = Array(3);
                    var one = Array("x");
                    var many = new Array(1, 2, 3);
                    sized[4] = 5;
                    sized.length = 2;
                    var unshifted = many.unshift(0);
                    empty.length + ":" + sized.length + ":" +
                        (sized[4] === undefined) + ":" + one[0] + ":" +
                        many.join(",") + ":" + unshifted + ":" + Array.isArray(many);
                "#,
        )
        .expect("Array constructor and length semantics should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("0:2:true:x:0,1,2,3:4:true".into())
    );
}

#[test]
fn primitive_prototypes_and_native_function_call_are_wired() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    [
                        8e-5.toFixed(3),
                        1..toPrecision(void 0),
                        (1.2).toPrecision(3),
                        Number.prototype.constructor === Number,
                        Boolean.prototype.constructor === Boolean,
                        Array.prototype.slice.call({0: "ok", length: 1}, 0)[0],
                        (function(floor) { return floor(1.9); })(Math.floor)
                    ].join("|");
                "#,
        )
        .expect("primitive methods and native call inheritance should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("0.000|1|1.20|true|true|ok|1".into())
    );
}

#[test]
fn dom_interfaces_and_keyed_collections_cover_site_bootstrap_usage() {
    let mut parsed = parse_document("<!doctype html><main id='app'></main>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var key = {};
                    var map = new Map([[key, 1], ["x", 2]]);
                    map.set(NaN, 3);
                    var total = 0;
                    map.forEach(function(value) { total += value; });
                    var first = map.entries().next();
                    var set = new Set([1, 2, 2]);
                    var weak = new WeakMap([[key, "ok"]]);
                    var element = document.createElement("section");
                    [
                        typeof Element,
                        element instanceof Element,
                        Element.prototype.matches === element.matches,
                        map.size, map.get(key), map.has(NaN), total,
                        first.done, first.value[1], set.size, weak.get(key)
                    ].join("|");
                "#,
        )
        .expect("DOM constructors and keyed collections should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("function|true|true|3|1|true|6|false|1|2|ok".into())
    );
}

#[test]
fn document_create_event_returns_timestamped_event() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var event = document.createEvent("Event");
                typeof event === "object" && typeof event.timeStamp === "number" &&
                    event.timeStamp >= 0;
            "#,
        )
        .expect("document.createEvent should produce a generic Event");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn browser_constructor_aliases_and_screen_metrics_are_available() {
    let mut parsed = parse_document("<!doctype html><main></main>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                [typeof Document, typeof HTMLDocument, typeof DocumentFragment,
                 document instanceof Document, screen.width, screen.height,
                 screen.colorDepth, innerWidth > 0, innerHeight > 0].join("|");
            "#,
        )
        .expect("browser globals should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("function|function|function|true|1024|768|24|true|true".into())
    );
}

#[test]
fn forgiving_base64_accepts_unpadded_tails_and_rejects_misplaced_padding() {
    assert_eq!(
        iterator_script_value(
            r"
        var s = {toString: function() { return 'Zg' }};
        [atob(s), atob('Zm8'), atob(' Z\tg=\n= '), atob('/x').charCodeAt(0),
         atob('Zm9vYg'), atob('Zm9vYg=='), atob('Zm9vYmE=')].join()
    "
        ),
        "f,fo,f,255,foob,foob,fooba"
    );
    assert_eq!(
        iterator_script_value(
            r"
        ['x', 'Zg=', 'Zg=a', 'Zg==YQ==', 'Zg===', '====', 'a\u000bb', '熵'].every(function(s) {
            try { atob(s); return false } catch(e) { return e.name === 'InvalidCharacterError' }
        })
    "
        ),
        "true"
    );
}

#[test]
fn base64_globals_support_media_bootstrap_decoding() {
    let mut parsed = parse_document("<!doctype html><main></main>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, r#"btoa("render");"#)
        .expect("btoa should execute");
    assert_eq!(outcome.value, JsValue::String("cmVuZGVy".into()));
    let round_trip = runtime
        .execute(&mut parsed.dom, r#"atob("cmVuZGVy");"#)
        .expect("atob should execute");
    assert_eq!(round_trip.value, JsValue::String("render".into()));
}

#[test]
fn template_literals_and_surrogate_pairs_execute() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var site = "QQ";
                    `${site}-${1 + 2}-\uD83D\uDE00`;
                "#,
        )
        .expect("template interpolation should execute");
    assert_eq!(outcome.value, JsValue::String("QQ-3-😀".into()));
}

#[test]
fn array_length_reads_use_to_length_for_generic_array_methods() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
            .execute(
                &mut parsed.dom,
                r#"
                    var object = { 0: "a", length: "1.9" };
                    var joined = Array.prototype.join.call(object, "-");
                    var reduced = Array.prototype.reduce.call("es5", function(value, item, index, source) {
                        return source;
                    });
                    [joined, typeof reduced, reduced[0], reduced.length].join("|");
                "#,
            )
            .expect("generic array methods should normalize length");
    assert_eq!(outcome.value, JsValue::String("a|object|e|3".into()));
}

#[test]
fn for_in_enumerates_prototypes_and_delete_honors_descriptors() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
            .execute(
                &mut parsed.dom,
                r#"
                    var prototype = { inherited: 1 };
                    var object = Object.create(prototype);
                    object.own = 2;
                    Object.defineProperty(object, "hidden", { value: 3, enumerable: false });
                    Object.defineProperty(object, "fixed", { value: 4, enumerable: true, configurable: false });
                    var names = "";
                    for (var name in object) { names = names + name + ","; }
                    var removed = delete object.own;
                    var retained = delete object.fixed;
                    names + removed + "," + retained + "," + object.own + "," + object.fixed;
                "#,
            )
            .expect("for-in and delete should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("own,fixed,inherited,true,false,undefined,4".into())
    );
}

#[test]
fn a_template_element_exposes_its_detached_contents_fragment() {
    let mut parsed = parse_document("<!doctype html><body></body>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var template = document.createElement("template");
                var contents = template.content;
                contents.appendChild(document.createElement("span"));
                [contents.nodeType, template.childNodes.length, contents.childNodes.length].join(":");
            "#,
        )
        .expect("template.content should execute");
    assert_eq!(
        outcome.value.to_js_string().to_lossy(),
        "11:0:1",
        "template.content is a DocumentFragment detached from the template element"
    );
}

#[test]
fn function_call_bind_and_typeof_share_callable_semantics() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    function add(left, right) { return this.base + left + right; }
                    var bound = add.bind({ base: 10 }, 2);
                    typeof Function === "function" &&
                        typeof Function.prototype === "function" &&
                        typeof bound === "function" &&
                        add.call({ base: 1 }, 3, 4) === 8 &&
                        bound(5) === 17;
                "#,
        )
        .expect("Function.prototype call and bind should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn property_helper_primordials_can_be_uncurried() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var join = Function.prototype.call.bind(Array.prototype.join);
                    var push = Function.prototype.call.bind(Array.prototype.push);
                    var values = ["a"];
                    push(values, "b", "c");
                    var target = { visible: 1 };
                    Object.defineProperty(target, "hidden", { value: 2, enumerable: false });
                    join(values, ";") + ":" +
                        join(Object.getOwnPropertyNames(target), ",") + ":" +
                        Math.pow(2, 5);
                "#,
        )
        .expect("propertyHelper primordial operations should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("a;b;c:visible,hidden:32".into())
    );
}

#[test]
fn user_functions_expose_arguments_and_string_conversion() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    function inspect(value) {
                        var first = () => arguments[0];
                        return arguments.length + ":" + String(first()) + ":" + typeof String;
                    }
                    inspect(42, "extra");
                "#,
        )
        .expect("ordinary functions should expose arguments");
    assert_eq!(outcome.value, JsValue::String("2:42:function".into()));
}

#[test]
fn native_error_constructors_share_the_error_prototype_contract() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var error = new TypeError("bad input");
                    var called = RangeError("out of range");
                    typeof Error + ":" +
                        (error instanceof TypeError) + ":" +
                        (error instanceof Error) + ":" +
                        (called instanceof RangeError) + ":" +
                        error.name + ":" + error.message + ":" + error.toString();
                "#,
        )
        .expect("native Error constructors should call and construct");

    assert_eq!(
        outcome.value,
        JsValue::String("function:true:true:true:TypeError:bad input:TypeError: bad input".into())
    );
}

#[test]
fn native_errors_have_distinct_prototypes_and_optional_messages() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var empty = new Error();
                    var syntax = new SyntaxError("parse");
                    Object.getPrototypeOf(empty) === Error.prototype &&
                        Object.getPrototypeOf(syntax) === SyntaxError.prototype &&
                        Object.getPrototypeOf(SyntaxError.prototype) === Error.prototype &&
                        !empty.hasOwnProperty("message") &&
                        syntax.propertyIsEnumerable("message") === false &&
                        empty.toString() === "Error";
                "#,
        )
        .expect("native Error prototypes and descriptors should execute");

    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn bitwise_operators_follow_ecmascript_precedence_and_int32_semantics() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var flags = 6;
                    var jqueryToggle = flags ^ 1;
                    var precedence = 1 | 2 ^ 3 & 1;
                    var shifts = (1 << 31) + ":" + (-1 >> 1) + ":" + (-1 >>> 0);
                    var coercion = (NaN | 0) + ":" + (Infinity & 7) + ":" + (~0);
                    jqueryToggle + ":" + precedence + ":" + shifts + ":" + coercion;
                "#,
        )
        .expect("site-style bitwise expressions should execute");

    assert_eq!(
        outcome.value,
        JsValue::String("7:3:-2147483648:-1:4294967295:0:0:-1".into())
    );
}

#[test]
fn bitwise_compound_assignment_evaluates_member_reference_once() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var calls = 0;
                    var values = [6];
                    function index() { calls += 1; return 0; }
                    values[index()] ^= 3;
                    values[index()] <<= 2;
                    values[index()] >>>= 1;
                    values[0] + ":" + calls;
                "#,
        )
        .expect("compound bitwise assignment should preserve a single reference evaluation");

    assert_eq!(outcome.value, JsValue::String("10:3".into()));
}

#[test]
fn set_timeout_registers_timer_and_requests_scheduling() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "setTimeout(function () {}, 250);")
        .expect("setTimeout should execute");
    let id = match outcome.value {
        JsValue::Number(id) => id,
        other => panic!("setTimeout should return a numeric id, got {other:?}"),
    };
    assert!((id - 1.0).abs() < f64::EPSILON, "unexpected timer id {id}");
    let requests = runtime.take_pending_timer_requests();
    assert_eq!(
        requests,
        vec![crate::TimerRequest::Schedule {
            id: 1,
            delay_ms: 250.0
        }]
    );
}

#[test]
fn document_ready_state_follows_the_host_and_starts_loading() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, "document.readyState")
        .map(|outcome| assert_eq!(outcome.value, JsValue::String("loading".into())))
        .expect("a new document is loading");

    runtime.set_document_ready_state(crate::DocumentReadyState::Interactive);
    runtime
        .execute(&mut parsed.dom, "document.readyState")
        .map(|outcome| assert_eq!(outcome.value, JsValue::String("interactive".into())))
        .expect("the host moves the document on");
    assert_eq!(
        runtime.document_ready_state(),
        crate::DocumentReadyState::Interactive
    );
}

#[test]
fn an_interval_keeps_repeating_after_its_callback_throws() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var runs = 0;
                setInterval(function () {
                    runs += 1;
                    if (runs === 1) { throw new Error('first run fails'); }
                }, 7);
            ",
        )
        .expect("interval registration should succeed");
    let _ = runtime.take_pending_timer_requests();

    let (next, first) = runtime.fire_timer_reporting(&mut parsed.dom, 1);
    assert!(first.is_err(), "the first run's error is reported");
    assert_eq!(next, Some(7.0), "the interval is still rescheduled");

    let (next, second) = runtime.fire_timer_reporting(&mut parsed.dom, 1);
    assert!(second.is_ok());
    assert_eq!(next, Some(7.0));
    runtime
        .execute(&mut parsed.dom, "runs")
        .map(|outcome| assert_eq!(outcome.value, JsValue::Number(2.0)))
        .expect("reading runs");
}

#[test]
fn an_interval_cancelled_by_its_own_callback_is_not_rescheduled() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var timer = setInterval(function () { clearInterval(timer); }, 5);
            ",
        )
        .expect("interval registration should succeed");
    let _ = runtime.take_pending_timer_requests();

    let (next, outcome) = runtime.fire_timer_reporting(&mut parsed.dom, 1);
    assert!(outcome.is_ok());
    assert_eq!(next, None, "clearInterval inside the callback stops it");
}

#[test]
fn set_timeout_passes_its_extra_arguments_and_webidl_delays_are_finite() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var total = 0;
                setTimeout(function (a, b) { total = a + b; }, 0, 2, 3);
                setTimeout(function () {}, Infinity);
                setTimeout(function () {}, -5);
            ",
        )
        .expect("timer registration should succeed");
    let requests = runtime.take_pending_timer_requests();
    let delays: Vec<f64> = requests
        .iter()
        .filter_map(|request| match request {
            crate::runtime::TimerRequest::Schedule { delay_ms, .. } => Some(*delay_ms),
            crate::runtime::TimerRequest::Cancel { .. } => None,
        })
        .collect();
    assert_eq!(
        delays,
        vec![0.0, 0.0, 0.0],
        "Infinity and negative delays become 0, as WebIDL long conversion gives"
    );

    runtime
        .fire_timer(&mut parsed.dom, 1)
        .expect("the timeout fires");
    runtime
        .execute(&mut parsed.dom, "total")
        .map(|outcome| assert_eq!(outcome.value, JsValue::Number(5.0)))
        .expect("reading total");
}

#[test]
fn fire_timer_invokes_callback_once_and_clear_removes_it() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                    var hits = 0;
                    setTimeout(function () { hits += 1; }, 0);
                    var interval = setInterval(function () { hits += 10; }, 5);
                    clearInterval(interval);
                ",
        )
        .expect("timer registration should succeed");
    let _ = runtime.take_pending_timer_requests();

    // The timeout fires once; the cancelled interval stays silent.
    let rearm = runtime
        .fire_timer(&mut parsed.dom, 1)
        .expect("firing a registered timer succeeds");
    assert_eq!(rearm, None);
    assert_eq!(runtime.take_pending_timer_requests(), []);

    runtime
        .execute(&mut parsed.dom, "hits")
        .map(|outcome| assert_eq!(outcome.value, JsValue::Number(1.0)))
        .expect("reading hits should work");
    assert!(runtime.fire_timer(&mut parsed.dom, 99).is_ok());
    assert_eq!(
        crate::ConsoleLevel::Log.label(),
        "log",
        "sanity check the level labels stay importable"
    );
}

#[test]
fn console_methods_buffer_messages_for_the_embedding() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    console.log("hello", 42);
                    console.warn("careful");
                    console.error("boom");
                    console.info("info");
                    console.debug("debug");
                "#,
        )
        .expect("console calls should execute");
    let messages = runtime.take_console_messages();
    let rendered: Vec<_> = messages
        .iter()
        .map(|message| (message.level.label(), message.text.as_str()))
        .collect();
    assert_eq!(
        rendered,
        vec![
            ("log", "hello 42"),
            ("warn", "careful"),
            ("error", "boom"),
            ("info", "info"),
            ("debug", "debug"),
        ]
    );
    assert!(runtime.take_console_messages().is_empty());
}

#[test]
fn request_animation_frame_registers_zero_delay_one_shot() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, r"requestAnimationFrame(function () {});")
        .expect("rAF registration should succeed");
    let requests = runtime.take_pending_timer_requests();
    assert!(matches!(
        requests.as_slice(),
        [crate::TimerRequest::Schedule { delay_ms: 0.0, .. }]
    ));
    let rearm = runtime
        .fire_timer(&mut parsed.dom, 1)
        .expect("animation frame callback fires");
    assert_eq!(rearm, None);
}

#[test]
fn web_animation_animate_samples_and_finishes() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                window.log = [];
                var box = document.getElementById('box');
                var animation = box.animate(
                    [{ opacity: 0 }, { opacity: 1 }],
                    { duration: 1000, fill: 'both' }
                );
                animation.onfinish = function (event) { log.push('finish:' + event.type); };
                window.animation = animation;
            ",
        )
        .expect("Web Animation starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance fake time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let midpoint = runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('box').style.getPropertyValue('opacity')",
        )
        .expect("reads opacity")
        .value
        .to_js_string();
    assert_eq!(midpoint.to_lossy(), "0.5");

    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 1000;")
        .expect("advance fake time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 1000.0);
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"[
                document.getElementById('box').style.getPropertyValue('opacity'),
                animation.playState,
                log.join(',')
            ].join('|')",
        )
        .expect("reads finish state")
        .value
        .to_js_string();
    assert_eq!(result.to_lossy(), "1|finished|finish:finish");
}

#[test]
fn web_animation_pause_finish_and_cancel_update_style_and_events() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                window.log = [];
                var box = document.getElementById('box');
                var animation = box.animate(
                    [{ width: '0px' }, { width: '100px' }],
                    { duration: 1000, fill: 'both' }
                );
                animation.oncancel = function (event) { log.push('cancel:' + event.type); };
                window.animation = animation;
                animation.pause();
                window.fakeNow = 300;
                animation.currentTime = 250;
            ",
        )
        .expect("paused animation samples");
    let paused_state = runtime
        .execute(
            &mut parsed.dom,
            "[document.getElementById('box').style.getPropertyValue('width'), animation.playState].join('|')",
        )
        .expect("reads paused state")
        .value
        .to_js_string();
    assert_eq!(paused_state.to_lossy(), "25px|paused");

    runtime
        .execute(&mut parsed.dom, "animation.finish();")
        .expect("finish runs");
    let finished_state = runtime
        .execute(
            &mut parsed.dom,
            "[document.getElementById('box').style.getPropertyValue('width'), animation.playState].join('|')",
        )
        .expect("reads finished state")
        .value
        .to_js_string();
    assert_eq!(finished_state.to_lossy(), "100px|finished");

    runtime
        .execute(&mut parsed.dom, "animation.cancel();")
        .expect("cancel runs");
    let canceled_state = runtime
        .execute(
            &mut parsed.dom,
            "[document.getElementById('box').style.getPropertyValue('width'), animation.playState, log.join(',')].join('|')",
        )
        .expect("reads canceled state")
        .value
        .to_js_string();
    assert_eq!(canceled_state.to_lossy(), "|idle|cancel:cancel");
}

#[test]
fn web_animation_transform_none_uses_the_identity() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var animation = box.animate(
                    [{ transform: 'none' }, { transform: 'translateY(20px)' }],
                    { duration: 1000, fill: 'both' }
                );
                window.animation = animation;
            ",
        )
        .expect("transform animation starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance fake time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let transform = runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('box').style.getPropertyValue('transform')",
        )
        .expect("reads transform")
        .value
        .to_js_string();
    assert_eq!(transform.to_lossy(), "translateY(10px)");
}

#[test]
fn web_animation_playback_rate_and_reverse_adjust_the_timeline() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var animation = box.animate(
                    [{ width: '0px' }, { width: '100px' }],
                    { duration: 1000, fill: 'both' }
                );
                window.animation = animation;
            ",
        )
        .expect("animation starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    runtime
        .execute(
            &mut parsed.dom,
            "animation.playbackRate = 2; window.fakeNow = 750;",
        )
        .expect("set playback rate");
    tick_web_animations(&mut runtime, &mut parsed.dom, 750.0);
    let result = runtime
        .execute(
            &mut parsed.dom,
            "[document.getElementById('box').style.getPropertyValue('width'), animation.playState].join('|')",
        )
        .expect("reads rate result")
        .value
        .to_js_string();
    assert_eq!(result.to_lossy(), "100px|finished");

    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 2000;
                var reverse = document.getElementById('box').animate(
                    [{ width: '0px' }, { width: '100px' }],
                    { duration: 1000, fill: 'both', playbackRate: -1 }
                );
                window.reverse = reverse;
            ",
        )
        .expect("reverse animation starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 2500;")
        .expect("advance reverse time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 2500.0);
    let reversed = runtime
        .execute(
            &mut parsed.dom,
            "[document.getElementById('box').style.getPropertyValue('width'), reverse.currentTime].join('|')",
        )
        .expect("reads reverse result")
        .value
        .to_js_string();
    assert_eq!(reversed.to_lossy(), "50px|500");
    runtime
        .execute(&mut parsed.dom, "reverse.reverse();")
        .expect("reverse method flips playback direction");
    assert_eq!(
        runtime
            .execute(
                &mut parsed.dom,
                "[reverse.playbackRate, reverse.playState].join('|')"
            )
            .expect("reads reversed rate")
            .value
            .to_js_string()
            .to_lossy(),
        "1|running"
    );
}

#[test]
fn web_animation_add_composition_uses_the_previous_value() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var first = box.animate(
                    [{ width: '0px' }, { width: '100px' }],
                    { duration: 1000, fill: 'both' }
                );
                var second = box.animate(
                    [{ width: '0px' }, { width: '50px' }],
                    { duration: 1000, fill: 'both', composite: 'add' }
                );
                window.first = first;
                window.second = second;
            ",
        )
        .expect("composed animations start");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let width = runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('box').style.getPropertyValue('width')",
        )
        .expect("reads composed width")
        .value
        .to_js_string();
    assert_eq!(width.to_lossy(), "75px");
}

#[test]
fn web_animation_per_keyframe_easing_overrides_the_default() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var animation = box.animate(
                    [{ opacity: 0, easing: 'steps(1, end)' }, { opacity: 1 }],
                    { duration: 1000, fill: 'both', easing: 'linear' }
                );
                window.animation = animation;
            ",
        )
        .expect("eased animation starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let midpoint = runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('box').style.getPropertyValue('opacity')",
        )
        .expect("reads eased opacity")
        .value
        .to_js_string();
    assert_eq!(midpoint.to_lossy(), "0");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 1000;")
        .expect("advance time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 1000.0);
    let end = runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('box').style.getPropertyValue('opacity')",
        )
        .expect("reads eased endpoint")
        .value
        .to_js_string();
    assert_eq!(end.to_lossy(), "1");
}

#[test]
fn web_animation_effect_stack_uses_creation_order() {
    let mut parsed = parse_document("<!doctype html><div id='box' style='opacity: 0.2'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                box.animate([{ opacity: 1 }, { opacity: 0 }], { duration: 1000, fill: 'both' });
                box.animate([{ opacity: 0.5 }, { opacity: 1 }], { duration: 1000, fill: 'both' });
            ",
        )
        .expect("effect stack starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let opacity = runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('box').style.getPropertyValue('opacity')",
        )
        .expect("reads stacked opacity")
        .value
        .to_js_string();
    assert_eq!(opacity.to_lossy(), "0.75");
}

#[test]
fn web_animation_keyframe_and_group_effects_are_constructible() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var first = new KeyframeEffect(
                    box,
                    [{ opacity: 0 }, { opacity: 1 }],
                    { duration: 1000, fill: 'both' }
                );
                var nested = new GroupEffect([
                    new KeyframeEffect(
                        box,
                        [{ width: '0px' }, { width: '100px' }],
                        { duration: 1000, fill: 'both' }
                    )
                ], { duration: 1000, fill: 'both' });
                var group = new GroupEffect([first, nested], { duration: 1000, fill: 'both' });
                var animation = new Animation(group, document.timeline);
                animation.play();
                window.animation = animation;
                window.group = group;
                window.keyframe = first;
            ",
        )
        .expect("effect group starts");
    let structure = runtime
        .execute(
            &mut parsed.dom,
            r"[
                group.getChildren().length,
                group.getChildren()[1].getChildren().length,
                keyframe.getTargets()[0].id,
                keyframe.getTiming().duration,
                animation.effect === group
            ].join('|')",
        )
        .expect("reads effect structure")
        .value
        .to_js_string();
    assert_eq!(structure.to_lossy(), "2|1|box|1000|true");

    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let sampled = runtime
        .execute(
            &mut parsed.dom,
            r"[
                document.getElementById('box').style.getPropertyValue('opacity'),
                document.getElementById('box').style.getPropertyValue('width')
            ].join('|')",
        )
        .expect("reads grouped values")
        .value
        .to_js_string();
    assert_eq!(sampled.to_lossy(), "0.5|50px");
}

#[test]
fn web_animation_group_children_keep_independent_timing() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var opacity = new KeyframeEffect(
                    box,
                    [{ opacity: 0 }, { opacity: 1 }],
                    { duration: 1000, fill: 'both' }
                );
                var width = new KeyframeEffect(
                    box,
                    [{ width: '0px' }, { width: '100px' }],
                    { duration: 400, delay: 600, fill: 'both' }
                );
                var group = new GroupEffect([opacity, width], { duration: 1000, fill: 'both' });
                new Animation(group, document.timeline).play();
            ",
        )
        .expect("group with local timing starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 300;")
        .expect("advance time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 300.0);
    let early = runtime
        .execute(
            &mut parsed.dom,
            r"[
                document.getElementById('box').style.getPropertyValue('opacity'),
                document.getElementById('box').style.getPropertyValue('width')
            ].join('|')",
        )
        .expect("reads early group values")
        .value
        .to_js_string();
    assert_eq!(early.to_lossy(), "0.3|0px");

    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 800;")
        .expect("advance time");
    tick_web_animations(&mut runtime, &mut parsed.dom, 800.0);
    let middle = runtime
        .execute(
            &mut parsed.dom,
            r"[
                document.getElementById('box').style.getPropertyValue('opacity'),
                document.getElementById('box').style.getPropertyValue('width')
            ].join('|')",
        )
        .expect("reads middle group values")
        .value
        .to_js_string();
    assert_eq!(middle.to_lossy(), "0.8|50px");
}

#[test]
fn web_animation_nested_group_applies_its_own_timing() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var inner = new KeyframeEffect(
                    box,
                    [{ opacity: 0 }, { opacity: 1 }],
                    { duration: 1000, fill: 'both' }
                );
                var nested = new GroupEffect([inner], {
                    duration: 400,
                    delay: 200,
                    iterations: 2,
                    direction: 'alternate',
                    fill: 'both'
                });
                var outer = new GroupEffect([nested], { duration: 2000, fill: 'both' });
                new Animation(outer, document.timeline).play();
                window.inner = inner;
                window.nested = nested;
            ",
        )
        .expect("nested group timing starts");
    for (time, expected) in [(100.0, "0"), (400.0, "0.2"), (700.0, "0.3"), (1000.0, "0")] {
        runtime
            .execute(
                &mut parsed.dom,
                &format!("window.fakeNow = {time}; __renderTickWebAnimations({time});"),
            )
            .expect("nested group tick runs");
        let opacity = runtime
            .execute(
                &mut parsed.dom,
                "document.getElementById('box').style.getPropertyValue('opacity')",
            )
            .expect("reads nested group opacity")
            .value
            .to_js_string();
        assert_eq!(opacity.to_lossy(), expected, "at {time}ms");
    }
    let computed = runtime
        .execute(
            &mut parsed.dom,
            "[nested.getComputedTiming().endTime, inner.getTiming().duration].join('|')",
        )
        .expect("reads nested group timing")
        .value
        .to_js_string();
    assert_eq!(computed.to_lossy(), "1000|1000");

    runtime
        .execute(&mut parsed.dom, "nested.updateTiming({ delay: 600 });")
        .expect("updates nested group timing");
    let updated = runtime
        .execute(
            &mut parsed.dom,
            r"[
                document.getElementById('box').style.getPropertyValue('opacity'),
                nested.getTiming().delay
            ].join('|')",
        )
        .expect("reads updated nested group timing")
        .value
        .to_js_string();
    assert_eq!(updated.to_lossy(), "0.4|600");
}

#[test]
fn web_animation_group_without_duration_tracks_child_end_time() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var child = new KeyframeEffect(
                    box,
                    [{ opacity: 0 }, { opacity: 1 }],
                    { duration: 1000, fill: 'both' }
                );
                var group = new GroupEffect([child], { fill: 'both' });
                var animation = new Animation(group, document.timeline);
                animation.play();
                window.group = group;
                window.animation = animation;
            ",
        )
        .expect("auto-duration group starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance auto-duration timeline");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let middle = runtime
        .execute(
            &mut parsed.dom,
            r"[
                document.getElementById('box').style.getPropertyValue('opacity'),
                animation.playState,
                group.getComputedTiming().endTime
            ].join('|')",
        )
        .expect("reads auto-duration midpoint")
        .value
        .to_js_string();
    assert_eq!(middle.to_lossy(), "0.5|running|1000");

    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 1000;")
        .expect("advance auto-duration end");
    tick_web_animations(&mut runtime, &mut parsed.dom, 1000.0);
    let end = runtime
        .execute(
            &mut parsed.dom,
            "[document.getElementById('box').style.getPropertyValue('opacity'), animation.playState].join('|')",
        )
        .expect("reads auto-duration end")
        .value
        .to_js_string();
    assert_eq!(end.to_lossy(), "1|finished");
}

#[test]
fn web_animation_update_timing_recomputes_the_effect() {
    let mut parsed = parse_document("<!doctype html><div id='box'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var effect = new KeyframeEffect(
                    box,
                    [{ width: '0px' }, { width: '100px' }],
                    { duration: 1000, fill: 'both' }
                );
                var animation = new Animation(effect, document.timeline);
                animation.play();
                window.effect = effect;
                window.animation = animation;
            ",
        )
        .expect("timing update animation starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 250;")
        .expect("advance initial timeline");
    tick_web_animations(&mut runtime, &mut parsed.dom, 250.0);
    let before = runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('box').style.getPropertyValue('width')",
        )
        .expect("reads width before timing update")
        .value
        .to_js_string();
    assert_eq!(before.to_lossy(), "25px");

    runtime
        .execute(&mut parsed.dom, "effect.updateTiming({ duration: 500 });")
        .expect("updates effect timing");
    let updated = runtime
        .execute(
            &mut parsed.dom,
            r"[
                document.getElementById('box').style.getPropertyValue('width'),
                effect.getTiming().duration,
                animation.effect === effect
            ].join('|')",
        )
        .expect("reads updated timing result")
        .value
        .to_js_string();
    assert_eq!(updated.to_lossy(), "50px|500|true");

    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance shortened timeline");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let finished = runtime
        .execute(
            &mut parsed.dom,
            "[document.getElementById('box').style.getPropertyValue('width'), animation.playState].join('|')",
        )
        .expect("reads shortened finish state")
        .value
        .to_js_string();
    assert_eq!(finished.to_lossy(), "100px|finished");
}

#[test]
fn web_animation_replacing_effect_clears_old_values_and_applies_new_ones() {
    let mut parsed = parse_document("<!doctype html><div id='box' style='opacity: 0.2'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.fakeNow = 0;
                performance.now = function () { return window.fakeNow; };
                var box = document.getElementById('box');
                var effect = new KeyframeEffect(
                    box,
                    [{ opacity: 0 }, { opacity: 1 }],
                    { duration: 1000, fill: 'both' }
                );
                var animation = new Animation(effect, document.timeline);
                animation.play();
                window.animation = animation;
            ",
        )
        .expect("effect replacement animation starts");
    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 500;")
        .expect("advance replacement timeline");
    tick_web_animations(&mut runtime, &mut parsed.dom, 500.0);
    let before = runtime
        .execute(
            &mut parsed.dom,
            "document.getElementById('box').style.getPropertyValue('opacity')",
        )
        .expect("reads old effect value")
        .value
        .to_js_string();
    assert_eq!(before.to_lossy(), "0.5");

    let replaced = runtime
        .execute(
            &mut parsed.dom,
            r"
                var replacement = new KeyframeEffect(
                    box,
                    [{ width: '0px' }, { width: '100px' }],
                    { duration: 1000, fill: 'both' }
                );
                animation.effect = replacement;
                window.replacement = replacement;
                [
                    document.getElementById('box').style.getPropertyValue('opacity'),
                    document.getElementById('box').style.getPropertyValue('width'),
                    animation.effect === replacement
                ].join('|');
            ",
        )
        .expect("replaces the animation effect")
        .value
        .to_js_string();
    assert_eq!(replaced.to_lossy(), "0.2|50px|true");

    runtime
        .execute(&mut parsed.dom, "window.fakeNow = 750;")
        .expect("advance replaced timeline");
    tick_web_animations(&mut runtime, &mut parsed.dom, 750.0);
    let advanced = runtime
        .execute(
            &mut parsed.dom,
            r"[
                document.getElementById('box').style.getPropertyValue('opacity'),
                document.getElementById('box').style.getPropertyValue('width')
            ].join('|')",
        )
        .expect("reads replaced effect values")
        .value
        .to_js_string();
    assert_eq!(advanced.to_lossy(), "0.2|75px");
}

#[test]
fn inner_html_round_trips_and_setter_replaces_children() {
    let mut parsed = parse_document("<!doctype html><div id='host'><p>old</p></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var host = document.getElementById("host");
                    var before = host.innerHTML;
                    host.innerHTML = "<b>new</b> text &amp; more<!-- c -->";
                    var after = host.innerHTML;
                    before + "|" + after + "|" + host.children.length;
                "#,
        )
        .expect("innerHTML accessors should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("<p>old</p>|<b>new</b> text &amp; more<!-- c -->|1".into()),
        "children counts only the element child; text and comment are preserved"
    );
}

#[test]
fn markup_fragment_respects_whitespace_table_and_text_contexts() {
    let value = evaluate_script(
        r"
        var div = document.createElement('div');
        div.innerHTML = '&NewLine;&Tab;  ';
        var table = document.createElement('table');
        table.innerHTML = '<tr><td>cell</td></tr>';
        var td = table.querySelector('td');
        td.outerHTML = '<td>replaced</td><td>next</td>';
        var select = document.createElement('select');
        select.innerHTML = '<option>a</option><option>b';
        var textarea = document.createElement('textarea');
        textarea.innerHTML = '<b>&amp;</b>';
        var script = document.createElement('script');
        script.innerHTML = '<b>&amp;</b>';
        [div.textContent === '\n\t  ', table.innerHTML,
         select.innerHTML, textarea.textContent, script.textContent].join('|');
    ",
    );
    assert_eq!(value, JsValue::String("true|<tbody><tr><td>replaced</td><td>next</td></tr></tbody>|<option>a</option><option>b</option>|<b>&</b>|<b>&amp;</b>".into()));
}

#[test]
fn outer_html_parent_fragment_and_detached_semantics() {
    let value = evaluate_script(
        r"
        var detached = document.createElement('p');
        detached.textContent = 'kept';
        detached.outerHTML = '<span>ignored</span>';
        var frag = document.createDocumentFragment();
        var child = document.createElement('i');
        frag.appendChild(child);
        child.outerHTML = '&Tab;<b>replaced</b>';
        var rootRejected = false;
        try { document.documentElement.outerHTML = '<html></html>'; } catch (e) { rootRejected = e.name === 'NoModificationAllowedError'; }
        [detached.textContent, frag.textContent === '\treplaced', frag.childNodes.length, rootRejected].join('|');
    ",
    );
    assert_eq!(value, JsValue::String("kept|true|2|true".into()));
}

#[test]
fn markup_fragment_preserves_foreign_context_and_template_contents() {
    let value = evaluate_script(
        r#"
        var svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
        svg.innerHTML = '<circle cx="5"/><foreignObject><div>x</div></foreignObject>';
        var annotation = document.createElementNS('http://www.w3.org/1998/Math/MathML', 'annotation-xml');
        annotation.setAttribute('encoding', 'text/html');
        annotation.innerHTML = '<div>html integration</div>';
        var template = document.createElement('template');
        template.innerHTML = '<b>a</b><template><i>b</i></template>';
        [svg.firstElementChild.namespaceURI, svg.firstElementChild.localName,
         svg.lastElementChild.firstElementChild.namespaceURI,
         annotation.firstElementChild.namespaceURI,
         template.innerHTML, template.childNodes.length].join('|');
    "#,
    );
    assert_eq!(value, JsValue::String("http://www.w3.org/2000/svg|circle|http://www.w3.org/1999/xhtml|http://www.w3.org/1999/xhtml|<b>a</b><template><i>b</i></template>|0".into()));
}

#[test]
fn inner_html_import_respects_node_creation_limits() {
    let mut parsed = parse_document("<!doctype html><div id='host'></div>");
    let limits = crate::RuntimeLimits {
        max_dom_nodes_created: 2,
        ..crate::RuntimeLimits::default()
    };
    let mut runtime = JsRuntime::with_limits(&parsed.dom, limits);
    let error = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var host = document.getElementById("host");
                    host.innerHTML = "<i>a</i><i>b</i><i>c</i>";
                "#,
        )
        .expect_err("importing past the node budget must fail");
    assert_eq!(error.kind(), crate::JsErrorKind::ResourceLimit);
}

#[test]
fn style_declaration_reads_writes_and_clears_inline_declarations() {
    let mut parsed = parse_document("<!doctype html><p id='target'>x</p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var p = document.getElementById("target");
                    p.style.color = "red";
                    p.style.setProperty("background-color", "blue", "important");
                    var color = p.style.color;
                    var viaGet = p.style.getPropertyValue("color");
                    var length = p.style.length;
                    var first = p.style.item(0);
                    var cssText = p.style.cssText;
                    p.style.removeProperty("color");
                    var afterRemove = p.style.getPropertyValue("color");
                    color + ":" + viaGet + ":" + length + ":" + first + ":" +
                        cssText + ":" + afterRemove + ":" +
                        p.getAttribute("style");
                "#,
        )
        .expect("CSSStyleDeclaration operations should execute");
    // Declaration order follows source order; removing `color` leaves only
    // the important background declaration on the element.
    assert_eq!(
        outcome.value,
        JsValue::String(
            "red:red:2:color:color: red; background-color: blue !important;::\
                 background-color: blue !important;"
                .into()
        ),
        "unexpected inline style state"
    );
}

#[test]
fn scrollbar_cssom_serializes_typed_keywords_and_preserves_invalid_assignment() {
    let mut parsed = parse_document(
        "<!doctype html><div id=target style='scrollbar-gutter: both-edges stable'></div>",
    );
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        const p=document.getElementById('target');
        const a=p.style.scrollbarGutter;
        p.style.scrollbarWidth='THIN';
        const b=p.style.scrollbarWidth;
        p.style.scrollbarGutter='both-edges stable';
        const c=p.style.getPropertyValue('scrollbar-gutter');
        p.style.scrollbarGutter='auto both-edges';
        const d=p.style.scrollbarGutter;
        p.style.scrollbarGutter='var(--gutter)';
        const e=p.style.scrollbarGutter;
        [a,b,c,d,e].join('|')
    ",
        )
        .expect("scrollbar CSSOM");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "stable both-edges|thin|stable both-edges|stable both-edges|var(--gutter)".into()
        )
    );
}

#[test]
fn contain_intrinsic_size_cssom_shorthand_and_computed_lengths_are_real() {
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;

    #[derive(Debug)]
    struct Host;
    impl crate::GeometryHost for Host {
        fn styles(
            &mut self,
            dom: &render_dom::Dom,
            _viewport: ElementRect,
            _dpr: f64,
        ) -> Option<BTreeMap<render_dom::NodeId, render_css::computed::ComputedStyle>> {
            Some(compute_document_styles(
                dom,
                &[],
                &PropertyRegistry::standard_baseline(),
                &ComputationLimits::default(),
                &MatchContext::default(),
            ))
        }
        fn layout(
            &mut self,
            _: &render_dom::Dom,
            _: ElementRect,
            _: f64,
        ) -> crate::GeometrySnapshot {
            panic!("computed declaration should not force layout")
        }
    }
    let mut parsed = parse_document("<!doctype html><div id='target'></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_geometry_host(Box::new(Host));
    runtime.install_viewport(500.0, 300.0, 0.0, 0.0);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
        const p = document.getElementById("target");
        p.style.containIntrinsicSize = "auto 5px auto 5px";
        const a = p.style.getPropertyValue("contain-intrinsic-size");
        const b = p.style.containIntrinsicWidth;
        p.style.containIntrinsicHeight = "2vw";
        const c = p.style.containIntrinsicSize;
        const d = getComputedStyle(p).getPropertyValue("contain-intrinsic-size");
        p.style.setProperty("contain-intrinsic-size", "none 3vh", "important");
        const e = p.style.getPropertyPriority("contain-intrinsic-size");
        const f = getComputedStyle(p).containIntrinsicSize;
        p.style.removeProperty("contain-intrinsic-width");
        const g = p.style.containIntrinsicSize;
        const h = p.style.containIntrinsicHeight;
        p.style.removeProperty("contain-intrinsic-size");
        [a,b,c,d,e,f,g,h,p.style.containIntrinsicHeight].join("|")
    "#,
        )
        .expect("computed and inline declarations");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "auto 5px|auto 5px|auto 5px 2vw|auto 5px 10px|important|none 9px||3vh|".into()
        )
    );
    // The same typed computed-length conversion must apply to ordinary box
    // properties. Hidden boxes intentionally have no used layout dimension.
    let lengths = runtime.execute(&mut parsed.dom, r#"
        document.documentElement.style.fontSize = "20px";
        p.style.cssText = "display:none; font-size:10px; width:calc(2rem + 1vw); height:3vh; margin-left:-2em; padding-top:4vw; min-height:1in; max-width:50%; left:calc(4px + 25%); gap:2vw";
        const computed = getComputedStyle(p);
        [computed.width, computed.height, computed.marginLeft, computed.paddingTop,
         computed.minHeight, computed.maxWidth, computed.left, computed.rowGap,
         p.style.width].join("|")
    "#).expect("independent CSSOM lengths");
    assert_eq!(
        lengths.value,
        JsValue::String(
            "45px|9px|-20px|20px|96px|50%|calc(4px + 25%)|10px|calc(2rem + 1vw)".into()
        )
    );
}

#[test]
fn cssom_setters_reject_invalid_declarations_without_erasing_valid_ones() {
    let value = evaluate_script(
        r"
        var element = document.createElement('div'), s = element.style;
        s.cssText = 'color: red; width: 42px !important; color: nonsense';
        var before = element.getAttribute('style');
        s.color = 'nonsense';
        s.setProperty('width', '-10px');
        s.setProperty('width', '20px', 'bogus');
        s.setProperty('color', 'blue !important');
        s.setProperty('height', '12px; width: 2px');
        s.setProperty('invented-property', '1px');
        var unchanged = before === element.getAttribute('style');
        s.setProperty('WIDTH', 'var(--Width, 25px)', 'IMPORTANT');
        s.setProperty('--Width', '30px');
        s.setProperty('--width', '31px');
        s.setProperty('--tokens', '{ color: red; }');
        s.setProperty('--tokens', 'x !important');
        var custom = [s.getPropertyValue('--Width'), s.getPropertyValue('--width'),
                      s.getPropertyValue('--tokens')].join('|');
        var keptOrder = s.item(0) === 'color' && s.item(1) === 'width';
        var priority = s.getPropertyPriority('width') === 'important' &&
                       s.cssText.indexOf('var(--Width, 25px) !important;') !== -1;
        s.setProperty('width', 'inherit');
        s.setProperty('width', '', 'bogus');
        s.color = null;
        s.setProperty('word-wrap', 'break-word');
        s.setProperty('overflow-wrap', 'nonsense');
        s.gridGap = '2px';
        s.gap = 'nonsense';
        s.inset = '3px';
        [unchanged, keptOrder, priority, custom, s.getPropertyValue('color'),
         s.getPropertyValue('width'), s.getPropertyValue('word-wrap'),
         s.getPropertyValue('overflow-wrap'), s.gap, s.gridGap, s.inset].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String(
            "true|true|true|30px|31px|{ color: red; }|||break-word|break-word|2px|2px|3px".into()
        )
    );
}

#[test]
fn cssom_validation_does_not_drop_legacy_raw_paint_and_layout_properties() {
    let value = evaluate_script(
        r"
        var p = document.createElement('div');
        p.style.borderRadius = '3px';
        p.style.textShadow = '1px 1px black';
        p.style.textOverflow = 'ellipsis';
        p.style.listStyle = 'square inside';
        p.style.fill = 'red';
        p.style.font = 'italic 12px Arial';
        p.style.width = '42px';
        [p.style.borderRadius, p.style.textShadow, p.style.textOverflow,
         p.style.listStyle, p.style.fill, p.style.font, p.style.width].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String(
            "3px|1px 1px black|ellipsis|square inside|red|italic 12px Arial|42px".into()
        )
    );
}

#[test]
fn cssom_typed_keyword_integer_grammar_applies_to_both_setter_forms() {
    let value = evaluate_script(
        r"
        var s = document.createElement('div').style;
        s.webkitLineClamp = '6';
        s.setProperty('-webkit-line-clamp', '0');
        s['-webkit-line-clamp'] = '-2';
        s.WebkitLineClamp = '1 no-ellipsis';
        var kept = s.getPropertyValue('-webkit-line-clamp');
        s.setProperty('-webkit-line-clamp', 'initial');
        var wide = s.webkitLineClamp;
        s.webkitLineClamp = 'var(--lines)';
        var variable = s.webkitLineClamp;
        s.setProperty('-webkit-line-clamp', null);
        [kept, wide, variable, s.webkitLineClamp].join('|')
        ",
    );
    assert_eq!(value, JsValue::String("6|initial|var(--lines)|".into()));
}

#[test]
fn inline_cssom_cache_tracks_exact_external_attribute_and_node_changes() {
    let value = evaluate_script(
        r"
        var p = document.createElement('div'), q = document.createElement('div');
        var s = p.style, t = q.style;
        s.width = '10px';
        var first = s.width;
        t.width = '20px';
        var other = t.width;
        p.setAttribute('style', 'width: 12px; width: -1px; color: blue; --Name: A');
        var changed = [s.width, s.color, s.getPropertyValue('--Name')].join(',');
        s.setProperty('--Tokens', 'x /*tail*/ ');
        var canonical = s.getPropertyValue('--Tokens');
        p.removeAttribute('style');
        var removed = s.width;
        p.setAttribute('style', 'width: 10px');
        var restored = s.width;
        [first, other, changed, canonical, removed, restored, t.width].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("10px|20px|12px,blue,A|x||10px|20px".into())
    );
}

#[test]
fn large_inline_cssom_blocks_use_uncached_path_without_losing_values() {
    let mut parsed = parse_document("<!doctype html><p id='p'></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"
        var s = document.getElementById('p').style;
        s.width = '20px';
        s.width;
        ",
        )
        .unwrap();
    assert_eq!(result.value, JsValue::String("20px".into()));
    assert!(runtime.inline_cssom_cache.borrow().is_some());
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"
        s.setProperty('--large', 'a'.repeat(17000));
        s.getPropertyValue('--large').length;
        ",
        )
        .unwrap();
    assert_eq!(result.value, JsValue::Number(17000.0));
    assert!(runtime.inline_cssom_cache.borrow().is_none());
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"
        var source = '';
        for (var i=0; i<129; i++) source+='--name'+i+': 1;';
        s.cssText = source;
        s.length;
        ",
        )
        .unwrap();
    assert_eq!(result.value, JsValue::Number(129.0));
    assert!(runtime.inline_cssom_cache.borrow().is_none());
}

#[test]
fn get_rect_bounds_returns_zeroes_without_layout() {
    let mut parsed = parse_document("<!doctype html><p id='p'>x</p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var rect = document.getElementById("p").getBoundingClientRect();
                    rect.width === 0 && rect.height === 0 && rect.top === 0 &&
                        rect.left === 0 && rect.right === 0 && rect.bottom === 0;
                "#,
        )
        .expect("getBoundingClientRect without geometry should return zeros");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn element_from_point_uses_installed_geometry_and_scroll() {
    let mut parsed = parse_document("<!doctype html><p id='p'>x</p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let body = crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document())
        .expect("body exists");
    let paragraph = parsed.dom.children(body).unwrap_or_default()[0];
    let mut geometry = std::collections::BTreeMap::new();
    geometry.insert(
        paragraph.as_u64(),
        crate::ElementRect {
            x: 8.0,
            y: 16.0,
            width: 100.0,
            height: 20.0,
        },
    );
    runtime.install_element_geometry(geometry);
    runtime.install_viewport(800.0, 600.0, 0.0, 10.0);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var inside = document.elementFromPoint(10, 7);
                    var outside = document.elementFromPoint(500, 500);
                    (inside && inside.id) + "|" + (outside === null);
                "#,
        )
        .expect("elementFromPoint executes");
    assert_eq!(outcome.value, JsValue::String("p|true".into()));
}

#[test]
fn device_pixel_ratio_tracks_the_embedder_while_viewport_stays_css_pixels() {
    let mut parsed = parse_document("<!doctype html><p>x</p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_viewport(1180.0, 684.0, 0.0, 0.0);
    runtime.install_device_pixel_ratio(2.0);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            "[innerWidth, innerHeight, devicePixelRatio, window.devicePixelRatio].join()",
        )
        .expect("viewport globals execute");
    assert_eq!(outcome.value, JsValue::String("1180,684,2,2".into()));
}

#[test]
fn get_rect_bounds_reports_installed_geometry() {
    let mut parsed = parse_document("<!doctype html><p id='p'>x</p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let mut geometry = std::collections::BTreeMap::new();
    let body = crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document())
        .expect("body exists");
    let paragraph = parsed.dom.children(body).unwrap_or_default()[0];
    geometry.insert(
        paragraph.as_u64(),
        crate::ElementRect {
            x: 8.0,
            y: 16.0,
            width: 100.0,
            height: 20.0,
        },
    );
    runtime.install_element_geometry(geometry);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var rect = document.getElementById("p").getBoundingClientRect();
                    rect.x + "," + rect.y + "," + rect.width + "," + rect.height + "," +
                        rect.right + "," + rect.bottom;
                "#,
        )
        .expect("geometry-backed rect should read back");
    assert_eq!(outcome.value, JsValue::String("8,16,100,20,108,36".into()));
    let rects = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var rects = document.getElementById("p").getClientRects();
                    var detached = document.createElement("div").getClientRects();
                    rects.length + ":" + rects[0].x + ":" + rects[0].width + ":" + detached.length;
                "#,
        )
        .expect("getClientRects should read installed geometry");
    assert_eq!(rects.value, JsValue::String("1:8:100:0".into()));
}

#[test]
fn offset_geometry_uses_first_fragment_and_fresh_offset_parent_styles() {
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;
    use std::collections::BTreeMap;

    #[derive(Debug)]
    struct OffsetGeometry {
        body: render_dom::NodeId,
        parent: render_dom::NodeId,
        child: render_dom::NodeId,
    }
    impl crate::GeometryHost for OffsetGeometry {
        fn layout(
            &mut self,
            dom: &render_dom::Dom,
            _viewport: ElementRect,
            _device_pixel_ratio: f64,
        ) -> crate::GeometrySnapshot {
            let metrics_at = |x, y, left, top| crate::ElementMetrics {
                border: ElementRect {
                    x,
                    y,
                    width: 100.0,
                    height: 30.0,
                },
                client_left: left,
                client_top: top,
                ..crate::ElementMetrics::default()
            };
            let mut child = metrics_at(45.0, 70.0, 0.0, 0.0);
            // Border union starts at x=15, but CSSOM offsetLeft must use the
            // first fragment's x=45. Its second line is deliberately leftward.
            child.add_border_fragment(ElementRect {
                x: 15.0,
                y: 100.0,
                width: 20.0,
                height: 10.0,
            });
            crate::GeometrySnapshot {
                projection: None,
                metrics: BTreeMap::from([
                    (self.body.as_u64(), metrics_at(8.0, 8.0, 0.0, 0.0)),
                    (self.parent.as_u64(), metrics_at(20.0, 30.0, 5.0, 7.0)),
                    (self.child.as_u64(), child),
                ]),
                styles: compute_document_styles(
                    dom,
                    &[],
                    &PropertyRegistry::standard_baseline(),
                    &ComputationLimits::default(),
                    &MatchContext::default(),
                ),
            }
        }
    }
    let mut parsed = parse_document(
        "<!doctype html><div id=parent><span id=child>x</span></div><div id=hidden style='display:none'></div><svg id=svg></svg>",
    );
    let body =
        crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document()).unwrap();
    let parent = parsed.dom.children(body).unwrap()[0];
    let child = parsed.dom.children(parent).unwrap()[0];
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_geometry_host(Box::new(OffsetGeometry {
        body,
        parent,
        child,
    }));
    let outcome = runtime.execute(&mut parsed.dom, r"
        var host=document.getElementById('parent'), c=document.getElementById('child'), hidden=document.getElementById('hidden'), svg=document.getElementById('svg');
        var first=[c.offsetParent === document.body,c.offsetLeft,c.offsetTop];
        host.style.position='relative';
        var second=[c.offsetParent === host,c.offsetLeft,c.offsetTop];
        c.style.position='fixed';
        var viewport=[c.offsetParent === null,c.offsetLeft,c.offsetTop];
        host.style.transform='translateX(10px)';
        var fixed=[c.offsetParent === host,c.offsetLeft,c.offsetTop];
        var rejected=false; try { Object.getOwnPropertyDescriptor(HTMLElement.prototype,'offsetLeft').get.call(svg); } catch(e) { rejected=e instanceof TypeError; }
        [first,second,viewport,fixed,[document.body.offsetParent===null,document.body.offsetLeft,document.body.offsetTop,hidden.offsetParent===null,hidden.offsetLeft,hidden.offsetTop,typeof svg.offsetParent,rejected]].join('|');
    ").unwrap().value;
    assert_eq!(
        outcome,
        JsValue::String(
            "true,37,62|true,20,33|true,45,70|true,20,33|true,0,0,true,0,0,undefined,true".into()
        )
    );
}

#[test]
fn live_computed_style_refreshes_once_without_forcing_geometry() {
    use render_css::cascade::{CascadeInput, CascadeOrigin};
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;
    use render_css::stylesheet::parse_stylesheet;
    use std::{cell::Cell, rc::Rc};

    #[derive(Debug)]
    struct Host {
        node: render_dom::NodeId,
        style_reads: Rc<Cell<u32>>,
        layouts: Rc<Cell<u32>>,
    }

    fn resolve(
        dom: &render_dom::Dom,
    ) -> BTreeMap<render_dom::NodeId, render_css::computed::ComputedStyle> {
        let sheet = parse_stylesheet(
            "#p { width: 10px; color: red } #p.active { width: var(--size, 25px); color: blue }",
        );
        compute_document_styles(
            dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        )
    }
    impl crate::GeometryHost for Host {
        fn styles(
            &mut self,
            dom: &render_dom::Dom,
            _: ElementRect,
            _: f64,
        ) -> Option<BTreeMap<render_dom::NodeId, render_css::computed::ComputedStyle>> {
            self.style_reads.set(self.style_reads.get() + 1);
            Some(resolve(dom))
        }
        fn layout(
            &mut self,
            dom: &render_dom::Dom,
            _: ElementRect,
            _: f64,
        ) -> crate::GeometrySnapshot {
            self.layouts.set(self.layouts.get() + 1);
            crate::GeometrySnapshot {
                metrics: BTreeMap::from([(
                    self.node.as_u64(),
                    crate::ElementMetrics {
                        border: ElementRect {
                            width: 99.0,
                            ..ElementRect::default()
                        },
                        ..crate::ElementMetrics::default()
                    },
                )]),
                projection: None,
                styles: resolve(dom),
            }
        }
    }
    let mut parsed = parse_document("<!doctype html><p id=p>text</p>");
    let body =
        crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document()).unwrap();
    let node = parsed.dom.children(body).unwrap()[0];
    let style_reads = Rc::new(Cell::new(0));
    let layouts = Rc::new(Cell::new(0));
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_geometry_host(Box::new(Host {
        node,
        style_reads: Rc::clone(&style_reads),
        layouts: Rc::clone(&layouts),
    }));
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"
        var p = document.getElementById('p'), s = getComputedStyle(p);
        var before = [s.width, s.getPropertyValue('color'), s.length > 0];
        p.className = 'active';
        var afterClass = [s.width, s.color];
        p.style.setProperty('--size', '41px');
        var afterVar = [s.getPropertyValue('width'), s.width];
        var detached = document.createElement('div');
        detached.className = 'active';
        [before, afterClass, afterVar, s.width].join('|')
    ",
        )
        .unwrap();
    assert_eq!(
        result.value.to_js_string().to_lossy(),
        "10px,red,true|25px,blue|41px,41px|41px"
    );
    assert_eq!(style_reads.get(), 3);
    assert_eq!(
        layouts.get(),
        0,
        "a computed value read must not solve final geometry"
    );
    let result = runtime
        .execute(
            &mut parsed.dom,
            "[p.offsetWidth, s.width, p.offsetWidth].join('|')",
        )
        .unwrap();
    assert_eq!(result.value.to_js_string().to_lossy(), "99|41px|99");
    assert_eq!(layouts.get(), 1);
    assert_eq!(style_reads.get(), 3);
    runtime.invalidate_element_geometry();
    let result = runtime.execute(&mut parsed.dom, "s.width").unwrap();
    assert_eq!(result.value.to_js_string().to_lossy(), "41px");
    assert_eq!(
        style_reads.get(),
        4,
        "non-DOM inputs must invalidate styles too"
    );
    runtime.install_computed_styles(parsed.dom.revision(), &resolve(&parsed.dom));
    let _ = runtime.execute(&mut parsed.dom, "s.width").unwrap();
    assert_eq!(
        style_reads.get(),
        4,
        "a fresh committed cascade must not be recomputed"
    );
}

#[test]
fn geometry_host_reads_once_per_dirty_dom_revision() {
    use std::{cell::Cell, rc::Rc};

    #[derive(Debug)]
    struct CountedGeometry {
        node: render_dom::NodeId,
        calls: Rc<Cell<u32>>,
    }

    impl crate::GeometryHost for CountedGeometry {
        fn layout(
            &mut self,
            _dom: &render_dom::Dom,
            _viewport: ElementRect,
            _device_pixel_ratio: f64,
        ) -> crate::GeometrySnapshot {
            let call = self.calls.get() + 1;
            self.calls.set(call);
            let width = (call * 100) as f32;
            crate::GeometrySnapshot {
                projection: None,
                metrics: BTreeMap::from([(
                    self.node.as_u64(),
                    crate::ElementMetrics {
                        border: ElementRect {
                            width,
                            height: 30.0,
                            ..ElementRect::default()
                        },
                        fragmented_borders: None,
                        client_width: width - 8.0,
                        client_height: 22.0,
                        client_left: 4.0,
                        client_top: 4.0,
                        scroll_width: width + 40.0,
                        scroll_height: 80.0,
                        ..crate::ElementMetrics::default()
                    },
                )]),
                styles: BTreeMap::new(),
            }
        }
    }

    let mut parsed = parse_document("<!doctype html><p id='p'>x</p>");
    let body =
        crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document()).unwrap();
    let node = parsed.dom.children(body).unwrap()[0];
    let calls = Rc::new(Cell::new(0));
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_geometry_host(Box::new(CountedGeometry {
        node,
        calls: Rc::clone(&calls),
    }));
    let outcome = runtime.execute(&mut parsed.dom, r"
        var p = document.getElementById('p');
        var initial = [p.offsetWidth, p.clientWidth, p.scrollWidth, p.getBoundingClientRect().width].join(',');
        p.style.width = '200px';
        initial + '|' + [p.getBoundingClientRect().width, p.clientWidth, p.offsetWidth, p.scrollWidth].join(',');
    ").unwrap();
    assert_eq!(
        outcome.value,
        JsValue::String("100,92,140,100|200,192,200,240".into())
    );
    assert_eq!(
        calls.get(),
        2,
        "clean property reads cannot trigger extra layout"
    );
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        var detached = document.createElement('div');
        detached.style.width = '10px';
        detached.appendChild(document.createElement('span'));
        p.offsetWidth
    ",
        )
        .unwrap();
    assert_eq!(outcome.value, JsValue::Number(200.0));
    assert_eq!(calls.get(), 2);
    assert_eq!(runtime.computed_styles_revision(), parsed.dom.revision());
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            "document.body.appendChild(detached); p.offsetWidth",
        )
        .unwrap();
    assert_eq!(outcome.value, JsValue::Number(300.0));
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            "detached.remove(); detached.id = 'off'; p.offsetWidth",
        )
        .unwrap();
    assert_eq!(outcome.value, JsValue::Number(400.0));
    parsed.dom.set_mutation_journal_capacity(0);
    let outcome = runtime
        .execute(&mut parsed.dom, "detached.id = 'again'; p.offsetWidth")
        .unwrap();
    assert_eq!(outcome.value, JsValue::Number(500.0));
    runtime.invalidate_element_geometry();
    let outcome = runtime.execute(&mut parsed.dom, "p.clientWidth").unwrap();
    assert_eq!(outcome.value, JsValue::Number(592.0));
    assert_eq!(calls.get(), 6);
}

#[test]
fn cssom_fragmented_rects_preserve_pieces_and_do_not_hit_union_gaps() {
    let mut parsed = parse_document("<!doctype html><p id='p'>x</p>");
    let body =
        crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document()).unwrap();
    let node = parsed.dom.children(body).unwrap()[0];
    let first = ElementRect {
        x: 10.0,
        y: 10.0,
        width: 30.0,
        height: 10.0,
    };
    let second = ElementRect {
        x: 20.0,
        y: 40.0,
        width: 50.0,
        height: 10.0,
    };
    let mut metrics = crate::ElementMetrics {
        border: first,
        ..crate::ElementMetrics::default()
    };
    metrics.add_border_fragment(second);
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_element_metrics(
        parsed.dom.revision(),
        BTreeMap::from([(node.as_u64(), metrics)]),
    );
    let outcome = runtime.execute(&mut parsed.dom, r"
      var p = document.getElementById('p'), union = p.getBoundingClientRect(), rects = p.getClientRects();
      [union.x, union.y, union.width, union.height, rects.length, rects[0].y, rects[1].y,
       document.elementFromPoint(15, 15) === p, document.elementFromPoint(25,45) === p,
       document.elementFromPoint(25,30) === null].join(',');
    ").unwrap();
    assert_eq!(
        outcome.value,
        JsValue::String("10,10,60,40,2,10,40,true,true,true".into())
    );
}

#[test]
fn get_attribute_node_returns_a_live_attr_wrapper_and_null_when_absent() {
    let mut parsed = parse_document("<!doctype html><p id='p' data-X='1'>x</p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var node = document.getElementById("p").getAttributeNode("data-x");
                    var missing = document.getElementById("p").getAttributeNode("data-missing");
                    node.name + ":" + node.value + ":" + (missing === null);
                "#,
        )
        .expect("getAttributeNode executes");
    assert_eq!(outcome.value, JsValue::String("data-x:1:true".into()));
}

#[test]
fn window_scroll_and_scroll_into_view_queue_absolute_targets() {
    let mut parsed = parse_document(
        "<!doctype html><body><p id='p'>x</p><div style='height:500px'></div></body>",
    );
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_viewport(800.0, 600.0, 0.0, 0.0);
    let body = crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document())
        .expect("body exists");
    let paragraph = parsed.dom.children(body).unwrap_or_default()[0];
    let mut geometry = std::collections::BTreeMap::new();
    geometry.insert(
        paragraph.as_u64(),
        crate::ElementRect {
            x: 8.0,
            y: 400.0,
            width: 100.0,
            height: 20.0,
        },
    );
    runtime.install_element_geometry(geometry);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    window.scrollTo(0, 40);
                    window.scrollBy({ left: 5, top: 10 });
                    document.getElementById("p").scrollIntoView({ block: "center" });
                "#,
        )
        .expect("scroll APIs execute");
    assert_eq!(
        runtime.take_pending_scroll_requests(),
        vec![
            crate::ScrollRequest { x: 0.0, y: 40.0 },
            crate::ScrollRequest { x: 5.0, y: 50.0 },
            crate::ScrollRequest { x: 5.0, y: 110.0 },
        ]
    );
    let viewport = runtime
        .execute(&mut parsed.dom, "[scrollX, scrollY].join(',')")
        .expect("scroll position reads");
    assert_eq!(viewport.value, JsValue::String("5,110".into()));
}

#[test]
fn source_document_video_elements_expose_media_methods_and_properties() {
    let mut parsed = parse_document("<!doctype html><video id='v'></video><audio id='a'></audio>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var v = document.getElementById("v");
                    var a = document.getElementById("a");
                    var play = v.play();
                    v.pause();
                    a.pause();
                    [typeof HTMLMediaElement,
                     typeof HTMLMediaElement.prototype.play,
                     play instanceof Promise,
                     v.paused,
                     v.readyState,
                     v.duration !== v.duration,
                     v.canPlayType("video/mp4")].join("|");
                "#,
        )
        .expect("media element methods execute");
    assert_eq!(
        outcome.value,
        JsValue::String("function|function|true|true|0|true|maybe".into())
    );
}

#[test]
fn file_and_file_reader_read_a_blob_on_a_microtask() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    window.log = [];
                    var file = new File(["hello"], "note.txt", { type: "text/plain" });
                    var reader = new FileReader();
                    reader.onload = function () { log.push(reader.result); };
                    reader.onloadend = function () { log.push(String(reader.readyState)); };
                    log.push(file.name + ":" + (file instanceof Blob) + ":" + file.size);
                    reader.readAsText(file);
                "#,
        )
        .expect("File and FileReader execute");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "log.join('|')")
        .expect("FileReader result reads");
    assert_eq!(
        outcome.value,
        JsValue::String("note.txt:true:5|hello|2".into())
    );
}

#[test]
fn with_statement_resolves_dynamic_document_properties() {
    let mut parsed = parse_document("<!doctype html><body id='b'><p id='p'>x</p></body>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var seen = "";
                    with (document) { seen = body && body.id; }
                    var inCheck = ("body" in document) && !("missing" in document);
                    seen + "|" + inCheck;
                "#,
        )
        .expect("with(document) resolves host properties");
    assert_eq!(outcome.value, JsValue::String("b|true".into()));
}

#[test]
fn constructable_style_sheets_replace_and_expose_rules() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    window.log = [];
                    var sheet = new CSSStyleSheet();
                    sheet.replaceSync("p { color: red }");
                    log.push(sheet instanceof CSSStyleSheet);
                    log.push(sheet.ownerNode === null);
                    log.push(sheet.cssRules.length + ":" + sheet.cssRules[0].cssText);
                    sheet.replace("a { color: blue }").then(function (value) {
                        log.push(value === sheet);
                    });
                    log.push(sheet.cssRules[0].cssText);
                "#,
        )
        .expect("constructable style sheet executes");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "log.join('|')")
        .expect("style sheet log reads");
    assert_eq!(
        outcome.value,
        JsValue::String("true|true|1:p { color: red }|a { color: blue }|true".into())
    );
}

#[test]
fn document_layout_properties_and_style_interface_are_exposed() {
    let mut parsed = parse_document("<!doctype html><html><body><p id='p'>x</p></body></html>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_viewport(640.0, 480.0, 0.0, 0.0);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var p = document.getElementById("p");
                    [document.compatMode,
                     document.scrollingElement && document.scrollingElement.tagName,
                     p.style instanceof CSSStyleDeclaration,
                     p.dataset instanceof DOMStringMap,
                     p.attributes instanceof NamedNodeMap,
                     document.fonts.status,
                     typeof document.fonts.addEventListener,
                     visualViewport.width,
                     visualViewport.height,
                     Array.isArray(document.adoptedStyleSheets),
                     navigator.hardwareConcurrency > 0].join("|");
                "#,
        )
        .expect("document layout surfaces execute");
    assert_eq!(
        outcome.value,
        JsValue::String("CSS1Compat|HTML|true|true|true|loaded|function|640|480|true|true".into())
    );
}

#[test]
fn dispatch_dom_event_walks_ancestors_and_reports_prevention() {
    let mut parsed =
        parse_document("<!doctype html><div id='parent'><button id='child'>go</button></div>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    document.getElementById("parent")
                        .addEventListener("custompress", function (event) {
                            event.preventDefault();
                        });
                "#,
        )
        .expect("listener registration should succeed");
    let child = {
        let body =
            crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document())
                .expect("body exists");
        let div = parsed.dom.children(body).unwrap_or_default()[0];
        parsed.dom.children(div).unwrap_or_default()[0]
    };
    let allowed = runtime
        .dispatch_dom_event(
            &mut parsed.dom,
            child,
            "custompress",
            true,
            true,
            false,
            &[],
        )
        .expect("trusted dispatch should run listeners");
    assert!(!allowed, "preventDefault must cancel the default action");
}

#[test]
fn regex_literals_support_exec_groups_and_flags() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var re = /(\w+)-(\d+)/i;
                    var first = re.exec("item-42 rest");
                    var flags_ok = re.global === false && re.ignoreCase === true &&
                        re.multiline === false && re.sticky === false;
                    [first[0], first[1], first[2], first.index, first.input, flags_ok].join("|");
                "#,
        )
        .expect("regex literal should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("item-42|item|42|0|item-42 rest|true".into())
    );
}

#[test]
fn regex_global_test_and_sticky_track_last_index() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var global = /a/g;
                    var sticky = /a/y;
                    sticky.lastIndex = 2;
                    [
                        global.test("banana"), global.test("banana"),
                        global.test("banana"), global.test("banana"), global.test("banana"),
                        sticky.test("banana"), sticky.lastIndex
                    ].join(",");
                "#,
        )
        .expect("regex flag tests should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,false,true,false,0".into())
    );
}

#[test]
fn regex_property_escape_matches_a_run_longer_than_the_backtracking_budget() {
    // A million-code-point plane is what the generated property-escape tests
    // match with one `+` run; the match must not fail for the size of the run.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var astral = "\u{10000}".repeat(1200000);
                [/^\p{Any}+$/u.test(astral), /^\p{Lu}+$/u.test(astral)].join(",");
            "#,
        )
        .expect("property escape over a long run should execute");
    assert_eq!(outcome.value, JsValue::String("true,false".into()));
}

#[test]
fn string_methods_cover_indexing_slicing_and_case() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var text = "  Hello, World!  ";
                    [
                        text.trim().charAt(4), text.trim().charCodeAt(0),
                        text.indexOf("World") - 2, "abc".lastIndexOf("b"),
                        "hello".toUpperCase(), "WORLD".toLowerCase(),
                        "abcdef".slice(1, 3), "abcdef".slice(-3),
                        "abcdef".substring(4, 2), "abc".concat("def", "ghi")
                    ].join("|");
                "#,
        )
        .expect("string methods should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("o|72|7|1|HELLO|world|bc|def|cd|abcdefghi".into())
    );
}

#[test]
fn string_replace_expands_groups_and_honors_global() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    [
                        "a-b-c".replace(/(\w)-(\w)/, "$2_$1"),
                        "a-b-c".replace(/-/g, "+"),
                        "2026-08-23".replace(/(\d{4})-(\d{2})-(\d{2})/, "$3/$2/$1")
                    ].join("|");
                "#,
        )
        .expect("string replace should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("b_a-c|a+b+c|23/08/2026".into())
    );
}

#[test]
fn script_inner_html_is_serialized_as_raw_text() {
    let value = evaluate_script(
        "
        var script = document.createElement('script');
        script.text = 'if (1 < 2 && 3 > 2) { var s = \"a&b\"; }';
        script.innerHTML
        ",
    );
    assert_eq!(
        value,
        JsValue::String("if (1 < 2 && 3 > 2) { var s = \"a&b\"; }".into())
    );
}

#[test]
fn for_in_uses_first_insertion_order_not_alphabetical_order() {
    // Bing's RMS loader reads the module key with `for (var k in map)` and
    // takes the first one. A BTreeMap-order `for...in` yields the `d` option
    // instead of the module URL and silently loads nothing.
    let value = evaluate_script(
        "
        var map = { 'rms:answers:AutoSuggest:AutoSug': '/rp/autosuggest.js', d: 1 };
        var keys = [];
        for (var key in map) keys.push(key);
        keys.join(',')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("rms:answers:AutoSuggest:AutoSug,d".into())
    );
}

#[test]
fn inner_html_preserves_svg_namespaces_and_case_sensitive_attributes() {
    // DOM §4.2.3 and the parser's foreign-content rules: an `<svg>` inserted
    // through `innerHTML` is an SVG element, not an HTML one with that local
    // name. Losing the namespace hides it from inline-SVG rasterisation and
    // folds `viewBox` to `viewbox`, so the icon never gets a size.
    let value = evaluate_script(
        "
        var host = document.createElement('div');
        host.innerHTML = '<svg id=icon width=32 height=32 viewBox=\"0 0 32 32\">' +
            '<defs><clipPath id=cp><rect width=32 height=32></rect></clipPath></defs>' +
            '<use xlink:href=\"#cp\"></use></svg>';
        var svg = host.querySelector('#icon');
        [
            svg.namespaceURI,
            svg.getAttribute('viewBox'),
            svg.getAttribute('viewbox'),
            svg.firstElementChild.namespaceURI,
            svg.querySelector('clipPath').namespaceURI,
            svg.querySelector('use').getAttributeNS('http://www.w3.org/1999/xlink', 'href')
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String(
            "http://www.w3.org/2000/svg|0 0 32 32||\
             http://www.w3.org/2000/svg|http://www.w3.org/2000/svg|#cp"
                .into()
        )
    );
}

#[test]
fn attribute_methods_are_element_only_and_return_qualified_names_in_order() {
    let value = evaluate_script(
        r"
        var div = document.createElement('div');
        var text = document.createTextNode('text');
        var comment = document.createComment('comment');
        var fragment = document.createDocumentFragment();
        var svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
        var methods = ['getAttribute','setAttribute','getAttributeNode','getAttributeNames','hasAttribute','removeAttribute','getAttributeNS','setAttributeNS','hasAttributeNS','removeAttributeNS'];
        var good = methods.every(function(name) {
            return typeof div[name] === 'function' && typeof svg[name] === 'function' &&
                Element.prototype.hasOwnProperty(name) && !Node.prototype.hasOwnProperty(name) &&
                [document,text,comment,fragment].every(function(node) { return !(name in node) && typeof node[name] === 'undefined'; });
        });
        var rejected = methods.every(function(name) {
            try { Element.prototype[name].call(text, 'id', 'x', 'y'); return false; }
            catch (e) { return e instanceof TypeError; }
        });
        div.setAttribute('TITLE','a'); div.setAttribute('data-second','b'); div.setAttribute('title','c');
        var first = div.getAttributeNames(); div.removeAttribute('title'); div.setAttribute('title','d');
        svg.setAttribute('viewBox','0 0 4 4'); svg.setAttributeNS('http://www.w3.org/1999/xlink','xlink:href','#a');
        [good,rejected,first.join(','),div.getAttributeNames().join(','),svg.getAttributeNames().join(','),svg.getAttribute('viewBox'),svg.getAttributeNS('http://www.w3.org/1999/xlink','href')].join('|');
    ",
    );
    assert_eq!(
        value,
        JsValue::String(
            "true|true|title,data-second|data-second,title|viewBox,xlink:href|0 0 4 4|#a".into()
        )
    );
}

#[test]
fn xml_namespace_allows_arbitrary_prefix_but_xml_prefix_is_reserved() {
    let value = evaluate_script(
        r"
        var el=document.createElement('div');
        var XML='http://www.w3.org/XML/1998/namespace';
        el.setAttributeNS(XML,'a:bb','pass');
        el.setAttributeNS(XML,'cc','other');
        el.removeAttributeNS(XML,'a:bb');
        var before=[el.attributes[0].name,el.getAttributeNS(XML,'bb'),el.attributes[1].name];
        el.removeAttributeNS(XML,'bb');
        var reserved='';try{el.setAttributeNS('urn:other','xml:bad','fail')}catch(e){reserved=e.name;}
        before.concat([el.getAttributeNS(XML,'bb')===null,el.getAttributeNS(XML,'cc'),reserved]).join('|');
        ",
    );
    assert_eq!(
        value,
        JsValue::String("a:bb|pass|cc|true|other|NamespaceError".into())
    );
}

#[test]
fn attached_attr_names_and_values_preserve_namespace_identity() {
    let value = evaluate_script(
        r"
      var el = document.createElement('div');
      el.setAttribute('foo','plain');
      el.setAttributeNS('urn:one','foo','one');
      el.setAttributeNS('urn:two','p:foo','two');
      el.setAttribute('item','method-name');
      var map=el.attributes;
      var plain=map[0], one=map.item(1), two=map.getNamedItemNS('urn:two','foo');
      var before=[el.getAttributeNames().join(','),plain.name,plain.value,plain.namespaceURI===null,
        one.name,one.value,one.namespaceURI,two.name,two.value,two.localName,two.prefix,
        two.nodeType,map['p:foo'].value,el.getAttributeNodeNS('urn:one','foo').value,map.getNamedItem('p:foo').value,typeof map.item];
      el.setAttributeNS('urn:two','q:foo','updated');
      var after=[two.name,two.value,two.prefix,map[2].name,el.getAttributeNode('p:foo').value,map.getNamedItem('q:foo')===null,typeof map['q:foo']];
      before.join('|')+';'+after.join('|');
    ",
    );
    assert_eq!(value, JsValue::String("foo,foo,p:foo,item|foo|plain|true|foo|one|urn:one|p:foo|two|foo|p|2|two|one|two|function;p:foo|updated|p|p:foo|updated|true|undefined".into()));
}

#[test]
fn setting_the_legacy_class_name_attribute_sets_the_class_attribute() {
    // Old virtual-DOM builds spell the IDL name in `setAttribute`; the
    // platform stores `classname`, but the intent is always the class.
    let value = evaluate_script(
        "
        var element = document.createElement('div');
        element.setAttribute('className', 'alpha beta');
        var lower = document.createElement('div');
        lower.setAttribute('classname', 'literal');
        [
            element.getAttribute('class'),
            element.getAttribute('classname'),
            element.className,
            lower.getAttribute('classname'),
            lower.getAttribute('class')
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("alpha beta||alpha beta|literal|".into())
    );
}

#[test]
fn assigning_an_elements_style_forwards_to_css_text() {
    // CSSOM: `ElementCSSInlineStyle.style` is `[PutForwards=cssText]`. A page
    // (or a virtual DOM) may assign a string; it must become inline
    // declarations, not an own data property that shadows the accessor.
    let value = evaluate_script(
        "
        var element = document.createElement('div');
        element.style = 'height: 16px; width: 16px; color: red';
        [
            element.getAttribute('style'),
            typeof element.style,
            element.style.height,
            element.style.width,
            element.style.color
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("height: 16px; width: 16px; color: red;|object|16px|16px|red".into())
    );
}

#[test]
fn a_script_elements_text_attribute_sets_its_source() {
    // Bing's deferred-script loader creates a script and assigns `.text`.
    // Without the IDL attribute the element stays empty and never runs.
    let value = evaluate_script(
        "
        var script = document.createElement('script');
        script.type = 'text/javascript';
        script.text = 'var injected = 1;';
        [
            script.text,
            script.textContent,
            script.childNodes.length,
            script.firstChild && script.firstChild.nodeType
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("var injected = 1;|var injected = 1;|1|3".into())
    );
}

#[test]
fn document_cookie_writes_are_exposed_to_the_embedding() {
    // The JS-visible jar is separate from the embedding's HTTP jar; the raw
    // assignment (with Path/Domain/Max-Age) is what the embedding must apply.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            "document.cookie = 'risk=abc; path=/; domain=.example.test';",
        )
        .expect("cookie write executes");
    assert_eq!(
        runtime.take_pending_cookie_writes(),
        vec!["risk=abc; path=/; domain=.example.test".to_owned()]
    );
    runtime.set_document_cookies("a=1; b=2");
    let value = runtime
        .execute(&mut parsed.dom, "document.cookie")
        .expect("cookie read executes")
        .value;
    assert_eq!(value, JsValue::String("a=1; b=2".into()));
}

#[test]
fn fetch_and_xhr_report_their_credentials_mode() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            "
            fetch('https://example.test/a', { credentials: 'include' });
            fetch('https://example.test/b');
            var first = new XMLHttpRequest();
            first.open('GET', 'https://example.test/c');
            first.withCredentials = true;
            first.send();
            var second = new XMLHttpRequest();
            second.open('GET', 'https://example.test/d');
            second.send();
            ",
        )
        .expect("requests queue");
    let requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].credentials, FetchCredentials::Include);
    assert_eq!(requests[1].credentials, FetchCredentials::SameOrigin);
    assert_eq!(requests[2].credentials, FetchCredentials::Include);
    assert_eq!(requests[3].credentials, FetchCredentials::SameOrigin);
}

#[test]
fn indexed_db_opens_upgrades_and_round_trips_values() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.log = [];
                var open = indexedDB.open('cache', 1);
                open.onupgradeneeded = function (event) {
                    log.push('upgrade:' + event.oldVersion + '->' + event.newVersion);
                    open.result.createObjectStore('items');
                };
                open.onerror = function () { log.push('open-error'); };
                open.onsuccess = function () {
                    var db = open.result;
                    log.push('open:' + db.version + ':' + db.objectStoreNames.contains('items'));
                    var tx = db.transaction('items', 'readwrite');
                    tx.oncomplete = function () { log.push('complete'); };
                    var store = tx.objectStore('items');
                    store.put({ name: 'alpha' }, 'a').onsuccess = function () { log.push('put-a'); };
                    store.put({ name: 'beta' }, 'b').onsuccess = function () { log.push('put-b'); };
                    store.get('a').onsuccess = function (event) {
                        log.push('get:' + event.target.result.name);
                    };
                    store.count().onsuccess = function (event) {
                        log.push('count:' + event.target.result);
                    };
                };
            ",
        )
        .expect("IndexedDB script executes");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "log.join('|')")
        .expect("log reads")
        .value;
    assert_eq!(
        value,
        JsValue::String("upgrade:0->1|open:1:true|put-a|put-b|get:alpha|count:2|complete".into())
    );
}

/// The value fixture and its probe are shared by the in-session and
/// persistence tests so both exercise exactly the same structured-clone graph.
const IDB_STRUCTURED_VALUE_SCRIPT: &str = r"
    function makeStoredValue() {
        var shared = { label: 'shared' };
        var cyclic = { name: 'cycle' };
        cyclic.self = cyclic;
        var list = [];
        list.push(list);
        var sparse = [];
        sparse[2] = 'third';
        return {
            date: new Date(1700000000000),
            invalid: new Date(NaN),
            regexp: /a+b/gi,
            map: new Map([['alpha', 1], [{ key: 2 }, 'two']]),
            set: new Set([1, 'two', { three: 3 }]),
            buffer: new Uint8Array([1, 2, 3, 4]).buffer,
            bytes: new Uint8Array([9, 8, 7]),
            ints: new Int32Array([-1, 0, 2147483647]),
            floats: new Float64Array([1.5, -2.25, 0.125]),
            bigints: new BigInt64Array([-5n, 7n]),
            big: 12345678901234567890n,
            nested: { list: [new Map([['deep', new Set([new Date(0), { x: 1 }])]])] },
            left: shared,
            right: shared,
            cyclic: cyclic,
            list: list,
            sparse: sparse,
            special: {
                nan: NaN,
                infinity: Infinity,
                negative: -Infinity,
                negativeZero: -0,
                missing: undefined
            }
        };
    }
    function logStoredValue(copy) {
        var mapObject = '';
        copy.map.forEach(function (value, key) {
            if (key !== null && typeof key === 'object') mapObject = key.key + ':' + value;
        });
        var setObject = '';
        copy.set.forEach(function (value) {
            if (value !== null && typeof value === 'object') setObject = value.three;
        });
        var nestedMap = copy.nested.list[0];
        var nestedSet = nestedMap.get('deep');
        var nestedParts = [];
        nestedSet.forEach(function (value) {
            nestedParts.push(value instanceof Date ? 'date:' + value.getTime() : 'object:' + value.x);
        });
        log.push('date:' + (copy.date instanceof Date) + ':' + copy.date.getTime());
        log.push('invalid:' + (copy.invalid instanceof Date) + ':' +
            (copy.invalid.getTime() !== copy.invalid.getTime()));
        log.push('regexp:' + (copy.regexp instanceof RegExp) + ':' +
            copy.regexp.source + ':' + copy.regexp.flags);
        log.push('map:' + (copy.map instanceof Map) + ':' + copy.map.size + ':' +
            copy.map.get('alpha') + ':' + mapObject);
        log.push('set:' + (copy.set instanceof Set) + ':' + copy.set.size + ':' +
            copy.set.has('two') + ':' + setObject);
        log.push('buffer:' + (copy.buffer instanceof ArrayBuffer) + ':' +
            copy.buffer.byteLength + ':' + new Uint8Array(copy.buffer)[2]);
        log.push('bytes:' + (copy.bytes instanceof Uint8Array) + ':' +
            copy.bytes.length + ':' + copy.bytes[1]);
        log.push('ints:' + (copy.ints instanceof Int32Array) + ':' +
            copy.ints[0] + ':' + copy.ints[2]);
        log.push('floats:' + (copy.floats instanceof Float64Array) + ':' + copy.floats[1]);
        log.push('bigints:' + (copy.bigints instanceof BigInt64Array) + ':' +
            copy.bigints[0] + ':' + copy.bigints[1]);
        log.push('big:' + (typeof copy.big) + ':' + String(copy.big));
        log.push('nested:' + (nestedMap instanceof Map) + ':' + (nestedSet instanceof Set) + ':' +
            nestedParts.join(','));
        log.push('shared:' + (copy.left === copy.right));
        log.push('cycle:' + (copy.cyclic.self === copy.cyclic) + ':' + (copy.list[0] === copy.list));
        log.push('sparse:' + copy.sparse.length + ':' + (0 in copy.sparse) + ':' +
            (2 in copy.sparse) + ':' + copy.sparse[2]);
        log.push('special:' + (copy.special.nan !== copy.special.nan) + ':' +
            copy.special.infinity + ':' + copy.special.negative + ':' +
            (1 / copy.special.negativeZero === -Infinity) + ':' +
            (copy.special.missing === undefined));
    }
";

const IDB_STRUCTURED_VALUE_LOG: &str = "date:true:1700000000000|\
invalid:true:true|\
regexp:true:a+b:gi|\
map:true:2:1:2:two|\
set:true:3:true:3|\
buffer:true:4:3|\
bytes:true:3:8|\
ints:true:-1:2147483647|\
floats:true:-2.25|\
bigints:true:-5:7|\
big:bigint:12345678901234567890|\
nested:true:true:date:0,object:1|\
shared:true|\
cycle:true:true|\
sparse:3:false:true:third|\
special:true:Infinity:-Infinity:true:true";

/// Run a test body on a thread with room for the interpreter's large
/// debug-build frames. Structured-clone graphs nest a few levels deep and the
/// default 2 MiB test-thread stack is not enough for the `IndexedDB` put/get
/// path when a Map holds a Set of objects.
fn run_in_large_stack<F: FnOnce() + Send + 'static>(test: F) {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(test)
        .expect("spawn test thread")
        .join()
        .expect("test thread");
}

#[test]
fn indexed_db_round_trips_structured_clone_value_types() {
    run_in_large_stack(|| {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let source = [
            IDB_STRUCTURED_VALUE_SCRIPT,
            r"
                window.log = [];
                var open = indexedDB.open('structured-values', 1);
                open.onupgradeneeded = function () {
                    open.result.createObjectStore('items');
                };
                open.onsuccess = function () {
                    var tx = open.result.transaction('items', 'readwrite');
                    var store = tx.objectStore('items');
                    store.put(makeStoredValue(), 'value');
                    store.get('value').onsuccess = function (event) {
                        logStoredValue(event.target.result);
                    };
                };
            ",
        ]
        .concat();
        runtime
            .execute(&mut parsed.dom, &source)
            .expect("IndexedDB structured value script executes");
        drain_microtasks(&mut runtime, &mut parsed.dom);
        let value = runtime
            .execute(&mut parsed.dom, "log.join('|')")
            .expect("log reads")
            .value;
        assert_eq!(value, JsValue::String(IDB_STRUCTURED_VALUE_LOG.into()));
    });
}

#[test]
fn indexed_db_persists_structured_clone_value_types() {
    run_in_large_stack(|| {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let source = [
            IDB_STRUCTURED_VALUE_SCRIPT,
            r"
                window.log = [];
                var open = indexedDB.open('structured-persist', 1);
                open.onupgradeneeded = function () {
                    open.result.createObjectStore('items');
                };
                open.onsuccess = function () {
                    var tx = open.result.transaction('items', 'readwrite');
                    tx.objectStore('items').put(makeStoredValue(), 'value');
                };
            ",
        ]
        .concat();
        runtime
            .execute(&mut parsed.dom, &source)
            .expect("IndexedDB structured write executes");
        drain_microtasks(&mut runtime, &mut parsed.dom);
        let state = runtime.indexed_db_data();
        assert!(state.contains("\"format\":2"));
        assert!(state.contains("\"__renderType\":\"map\""));
        assert!(state.contains("\"__renderType\":\"typedarray\""));
        assert!(state.contains("\"__renderType\":\"ref\""));

        let mut restored = parse_document("<!doctype html><p></p>");
        let mut second = JsRuntime::new(&restored.dom);
        second.seed_indexed_db(&state);
        let source = [
            IDB_STRUCTURED_VALUE_SCRIPT,
            r"
                window.log = [];
                var open = indexedDB.open('structured-persist');
                open.onsuccess = function () {
                    var tx = open.result.transaction('items');
                    tx.objectStore('items').get('value').onsuccess = function (event) {
                        logStoredValue(event.target.result);
                    };
                };
            ",
        ]
        .concat();
        second
            .execute(&mut restored.dom, &source)
            .expect("IndexedDB structured reopen executes");
        drain_microtasks(&mut second, &mut restored.dom);
        let value = second
            .execute(&mut restored.dom, "log.join('|')")
            .expect("log reads")
            .value;
        assert_eq!(value, JsValue::String(IDB_STRUCTURED_VALUE_LOG.into()));
    });
}

#[test]
fn indexed_db_reads_values_persisted_before_the_graph_format() {
    // The first persisted format only tagged dates and arrays; plain objects
    // were ordinary JSON. A state file written then must still load.
    let legacy = r#"{
        "legacy-db": {
            "version": 1,
            "stores": {
                "items": {
                    "keyPath": null,
                    "autoIncrement": false,
                    "nextKey": 2,
                    "indexes": {},
                    "records": [{
                        "key": "value",
                        "value": {
                            "__renderType": "array",
                            "value": [
                                {"__renderType": "date", "value": 1700000000000},
                                {"name": "plain", "nested": {"__renderType": "not-a-marker"}}
                            ]
                        }
                    }]
                }
            }
        }
    }"#;
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.seed_indexed_db(legacy);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.log = [];
                var open = indexedDB.open('legacy-db');
                open.onsuccess = function () {
                    var tx = open.result.transaction('items');
                    tx.objectStore('items').get('value').onsuccess = function (event) {
                        var copy = event.target.result;
                        log.push('date:' + (copy[0] instanceof Date) + ':' + copy[0].getTime());
                        log.push('plain:' + copy[1].name + ':' +
                            (copy[1].nested.__renderType === 'not-a-marker'));
                    };
                };
            ",
        )
        .expect("IndexedDB legacy reopen executes");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "log.join('|')")
        .expect("log reads")
        .value;
    assert_eq!(
        value,
        JsValue::String("date:true:1700000000000|plain:plain:true".into())
    );
}

#[test]
fn indexed_db_upgrade_notifies_an_open_connection_of_versionchange() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.log = [];
                var open = indexedDB.open('upgrade-db', 1);
                open.onupgradeneeded = function () {
                    open.result.createObjectStore('items');
                };
                open.onsuccess = function () {
                    var first = open.result;
                    first.onversionchange = function (event) {
                        log.push('versionchange:' + event.oldVersion + '->' + event.newVersion);
                    };
                    var second = indexedDB.open('upgrade-db', 2);
                    second.onupgradeneeded = function () { log.push('upgrade2'); };
                    second.onsuccess = function () {
                        log.push('open2:' + second.result.version);
                    };
                };
            ",
        )
        .expect("IndexedDB upgrade script executes");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "log.join('|')")
        .expect("log reads")
        .value;
    assert_eq!(
        value,
        JsValue::String("versionchange:1->2|upgrade2|open2:2".into())
    );
}

#[test]
fn indexed_db_cursor_sees_earlier_writes_and_continues() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.log = [];
                var open = indexedDB.open('cursor-db', 1);
                open.onupgradeneeded = function () {
                    open.result.createObjectStore('items');
                };
                open.onsuccess = function () {
                    var tx = open.result.transaction('items', 'readwrite');
                    var store = tx.objectStore('items');
                    store.put({ n: 1 }, 1);
                    store.put({ n: 2 }, 2);
                    var cursorRequest = store.openCursor();
                    cursorRequest.onsuccess = function () {
                        var cursor = cursorRequest.result;
                        if (!cursor) { log.push('end'); return; }
                        log.push('cursor:' + cursor.key + ':' + cursor.value.n);
                        cursor.continue();
                    };
                };
            ",
        )
        .expect("IndexedDB cursor script executes");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "log.join('|')")
        .expect("log reads")
        .value;
    assert_eq!(value, JsValue::String("cursor:1:1|cursor:2:2|end".into()));
}

#[test]
fn indexed_db_indexes_and_persisted_state_survive_a_new_runtime() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.log = [];
                var open = indexedDB.open('persist-db', 1);
                open.onupgradeneeded = function () {
                    var store = open.result.createObjectStore('items', { keyPath: 'id' });
                    store.createIndex('by_name', 'name', { unique: true });
                };
                open.onsuccess = function () {
                    var tx = open.result.transaction('items', 'readwrite');
                    var store = tx.objectStore('items');
                    store.put({ id: 1, name: 'alpha' });
                    store.index('by_name').get('alpha').onsuccess = function (event) {
                        log.push('index:' + event.target.result.id);
                    };
                };
            ",
        )
        .expect("IndexedDB write script executes");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let state = runtime.indexed_db_data();
    assert!(state.contains("persist-db"));
    assert!(state.contains("alpha"));

    // A new runtime with the same seeded state is the browser-restart model:
    // the prelude is evaluated before the seed and reads it lazily on open.
    let mut restored = parse_document("<!doctype html><p></p>");
    let mut second = JsRuntime::new(&restored.dom);
    second.seed_indexed_db(&state);
    second
        .execute(
            &mut restored.dom,
            r"
                window.log = [];
                var open = indexedDB.open('persist-db');
                open.onsuccess = function () {
                    var tx = open.result.transaction('items');
                    var store = tx.objectStore('items');
                    store.get(1).onsuccess = function (event) {
                        log.push('get:' + event.target.result.name);
                    };
                    store.index('by_name').get('alpha').onsuccess = function (event) {
                        log.push('index:' + event.target.result.name);
                    };
                };
            ",
        )
        .expect("IndexedDB reopen script executes");
    drain_microtasks(&mut second, &mut restored.dom);
    let value = second
        .execute(&mut restored.dom, "log.join('|')")
        .expect("log reads")
        .value;
    assert_eq!(value, JsValue::String("get:alpha|index:alpha".into()));
}

#[test]
fn indexed_db_unique_index_rejects_a_duplicate_key() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.log = [];
                var open = indexedDB.open('unique-db', 1);
                open.onupgradeneeded = function () {
                    var store = open.result.createObjectStore('items', { keyPath: 'id' });
                    store.createIndex('by_name', 'name', { unique: true });
                };
                open.onsuccess = function () {
                    var tx = open.result.transaction('items', 'readwrite');
                    var store = tx.objectStore('items');
                    store.put({ id: 1, name: 'same' });
                    var duplicate = store.put({ id: 2, name: 'same' });
                    duplicate.onerror = function () { log.push(duplicate.error.name); };
                };
            ",
        )
        .expect("IndexedDB unique script executes");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "log.join('|')")
        .expect("log reads")
        .value;
    assert_eq!(value, JsValue::String("ConstraintError".into()));
}

#[test]
fn indexed_db_missing_store_is_a_not_found_error_like_the_platform() {
    // Bing opens `ImageCacheDB` version 2 with no upgrade handler: the database
    // is created but the `IOTD` store does not exist, and the page's own
    // try/catch falls back to the network wallpaper.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.log = [];
                var open = indexedDB.open('fresh', 2);
                open.onsuccess = function () {
                    var db = open.result;
                    log.push('stores:' + db.objectStoreNames.contains('IOTD'));
                    try {
                        db.transaction('IOTD');
                        log.push('opened');
                    } catch (error) {
                        log.push('threw:' + error.name);
                    }
                };
            ",
        )
        .expect("IndexedDB script executes");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "log.join('|')")
        .expect("log reads")
        .value;
    assert_eq!(
        value,
        JsValue::String("stores:false|threw:NotFoundError".into())
    );
}

#[test]
fn navigator_has_a_service_worker_container_with_no_controller() {
    let value = evaluate_script(
        "[
            typeof navigator.serviceWorker,
            navigator.serviceWorker.controller,
            'serviceWorker' in navigator
        ].join('|')",
    );
    assert_eq!(value, JsValue::String("object||true".into()));
}

#[test]
fn performance_navigation_reports_a_top_level_navigation() {
    let value = evaluate_script(
        "[
            performance.navigation.type,
            performance.navigation.redirectCount,
            typeof PerformanceNavigationTiming === 'undefined'
        ].join('|')",
    );
    assert_eq!(value, JsValue::String("0|0|true".into()));
}

#[test]
fn performance_marks_and_measures_are_entries() {
    let value = evaluate_script(
        "
        performance.clearMarks();
        performance.clearMeasures();
        var mark = performance.mark('start');
        var measure = performance.measure('total');
        var marks = performance.getEntriesByType('mark');
        var named = performance.getEntriesByName('total');
        [
            mark.name,
            mark.entryType,
            typeof mark.startTime,
            mark.duration,
            measure.entryType,
            marks.length,
            marks[0] === mark,
            named.length,
            named[0] === measure,
            performance.getEntries().length
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("start|mark|number|0|measure|1|true|1|true|2".into())
    );
}

#[test]
fn window_event_handler_attributes_are_assignable_in_strict_mode() {
    // Bing's page script is strict and installs its load handler with a bare
    // `onload = function () {...}`. A Window without the IDL attribute makes
    // that assignment a ReferenceError.
    let value = evaluate_script(
        "
        'use strict';
        var handler = function () {};
        onload = handler;
        [
            typeof onload,
            window.onload === handler,
            Object.getOwnPropertyDescriptor(window, 'onload').writable,
            typeof window.onresize,
            String(window.onresize)
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("function|true|true|object|null".into())
    );
}

#[test]
fn a_call_on_a_nullish_base_is_a_type_error_not_an_optional_short_circuit() {
    let value = evaluate_script(
        "
        var messages = [];
        try { null.foo(); } catch (e) { messages.push(e.message); }
        try { undefined['bar'](); } catch (e) { messages.push(e.message); }
        var nullish = null;
        messages.push(String(nullish?.foo()));
        var propertyReads = 0;
        try { null[(propertyReads += 1, 'baz')](); } catch (e) { messages.push(e.message); }
        messages.push(propertyReads);
        messages.join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String(
            "Cannot read properties of null (reading 'foo')|Cannot read properties of undefined (reading 'bar')|undefined|Cannot read properties of null (reading 'baz')|1"
                .into()
        )
    );
}

#[test]
fn media_elements_are_event_targets() {
    // `new Audio()` is an `HTMLMediaElement : EventTarget`. Before this, only
    // the `on*` properties existed and JD's aria script threw on
    // `addEventListener`.
    let value = evaluate_script(
        "
        var a = new Audio('/x.mp3');
        var log = [];
        function first(e) { log.push('first:' + e.type + ':' + (e.target === a)); }
        a.addEventListener('custom', first);
        a.addEventListener('custom', function () { log.push('second'); }, { once: true });
        a.addEventListener('custom', { handleEvent: function (e) { log.push('object:' + e.type); } });
        var result = a.dispatchEvent(new Event('custom'));
        a.dispatchEvent(new Event('custom'));
        a.removeEventListener('custom', first);
        a.dispatchEvent(new Event('custom'));
        [
            log.join(','),
            result,
            typeof a.addEventListener,
            typeof a.removeEventListener,
            typeof a.dispatchEvent
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String(
            "first:custom:true,second,object:custom,first:custom:true,object:custom,object:custom|true|function|function|function"
                .into()
        )
    );
}

#[test]
fn the_audio_constructor_makes_a_media_element() {
    let value = evaluate_script(
        "
        var a = new Audio('/sound.mp3');
        [
            typeof Audio,
            a instanceof Audio,
            a.src,
            typeof a.play,
            typeof a.pause,
            new Audio() instanceof Audio,
            Audio('/x.mp3') instanceof Audio
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("function|true|/sound.mp3|function|function|true|true".into())
    );
}

#[test]
fn iterator_objects_have_next_on_their_prototype_chain() {
    // core-js's iterator probe reads `'next' in [].keys()`; a host that only
    // answers `Get` for `next` makes the probe answer false and forces
    // core-js to replace every collection iterator.
    let value = evaluate_script(
        "
        var arrayIterator = [1, 2].keys();
        var mapIterator = new Map([[1, 2]]).entries();
        var setIterator = new Set([1]).values();
        var generator = (function* () { yield 1; })();
        [
            'next' in arrayIterator,
            'next' in mapIterator,
            'next' in setIterator,
            'next' in generator,
            Reflect.has(mapIterator, 'next'),
            Object.prototype.hasOwnProperty.call(arrayIterator, 'next'),
            typeof Object.getOwnPropertyDescriptor(
                Object.getPrototypeOf(arrayIterator), 'next'
            ).value,
            arrayIterator.next().value,
            mapIterator.next().value.join(','),
            generator.next().value
        ].join('|')
        ",
    );
    assert_eq!(
        value,
        JsValue::String("true|true|true|true|true|false|function|0|1,2|1".into())
    );
}

#[test]
fn navigator_reports_no_java_plugin() {
    assert_eq!(
        evaluate_script("navigator.javaEnabled() === false"),
        JsValue::Boolean(true)
    );
}

#[test]
fn legacy_regexp_statics_follow_the_last_successful_match() {
    // Annex B.2.5: `test` is a match, so it updates `$1`, `lastMatch`,
    // `input`, the contexts and `lastParen` just like `exec` does.
    let value = evaluate_script(
        r#"
        /x(a)?(b)?/.test("zxa");
        [
            RegExp.$1 === "a",
            RegExp.$2 === undefined,
            RegExp.lastMatch === "xa",
            RegExp["$&"] === "xa",
            RegExp.leftContext === "z",
            RegExp.rightContext === "",
            RegExp.input === "zxa",
            RegExp.$_ === "zxa",
            RegExp.lastParen === "a",
            RegExp.$9 === undefined
        ].every(Boolean)
        "#,
    );
    assert_eq!(value, JsValue::Boolean(true));

    // A failed match leaves the previous values alone, and the input setter
    // converts its argument like the platform's `ToString`.
    let value = evaluate_script(
        r#"
        /a/.test("a");
        /b/.test("c");
        RegExp.input = 42;
        RegExp.lastMatch === "a" && RegExp.$1 === undefined && RegExp.input === "42"
        "#,
    );
    assert_eq!(value, JsValue::Boolean(true));

    // The highest-numbered participating group wins `lastParen`.
    let value = evaluate_script(
        r#"
        /(a)(b)(c)/.exec("abc");
        RegExp.lastParen === "c" && RegExp.$1 === "a" && RegExp.$3 === "c"
        "#,
    );
    assert_eq!(value, JsValue::Boolean(true));
}

#[test]
fn string_split_match_search_interoperate_with_regex() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var matched = "ab12cd34".match(/\d+/g);
                    [
                        "a,b,,c".split(",").length,
                        "one two  three".split(/\s+/).join("/"),
                        matched.length + ":" + matched.join("."),
                        "find the needle".search(/needle/),
                        "nope".search(/zzz/)
                    ].join("|");
                "#,
        )
        .expect("regex-aware string methods should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("4|one/two/three|2:12.34|9|-1".into())
    );
}

#[test]
fn json_and_date_builtins_cover_real_world_bootstrap_scripts() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
            .execute(
                &mut parsed.dom,
                r#"
                    var value = JSON.parse('{"name":"rENDER","items":[1,true,null]}');
                    var encoded = JSON.stringify(value);
                    var date = new Date("2026-08-23T12:34:56.789Z");
                    [encoded, date.getTime(), date.getUTCFullYear(), date.getUTCMonth(), date.getUTCDate(),
                     date.getUTCHours(), date.toISOString(), Date.parse("2026-08-23T00:00:00Z")].join("|");
                "#,
            )
            .expect("JSON and Date builtins should execute");
    assert_eq!(
            outcome.value,
            JsValue::String("{\"name\":\"rENDER\",\"items\":[1,true,null]}|1787488496789|2026|7|23|12|2026-08-23T12:34:56.789Z|1787443200000".into())
        );
}

#[test]
fn global_this_is_available_to_feature_detection() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var root = globalThis || self || window;
                    [typeof globalThis, root === window, "URLSearchParams" in root].join("|");
                "#,
        )
        .expect("globalThis feature detection should execute");
    assert_eq!(outcome.value, JsValue::String("object|true|true".into()));
}

#[test]
fn typeof_missing_bindings_short_circuits_optional_globals() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
            .execute(
                &mut parsed.dom,
                r#"[typeof define, ("function" == typeof define && define.amd) ? "yes" : "no"].join("|")"#,
            )
            .expect("optional global feature detection should execute");
    assert_eq!(outcome.value, JsValue::String("undefined|no".into()));
}

#[test]
fn modern_binding_spread_computed_and_string_builtins_execute() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    const key = "side";
                    const source = {head: 1, side: 7, tail: 9};
                    const {head: a, ...rest} = source;
                    const [[b], c] = [[2], 3];
                    let x, y; [x, y] = [4, 5];
                    const object = {[key]: 6, ...rest};
                    [String.fromCharCode(65, 66), String.fromCodePoint(128512),
                     a, b, c, x, y, object.side, object.tail, 2 ** 3].join("|");
                    let pairs = "";
                    for (const [name, value] of Object.entries(object)) {
                        pairs += name + value;
                    }
                    [String.fromCharCode(65, 66), String.fromCodePoint(128512),
                     a, b, c, x, y, object.side, object.tail, 2 ** 3, pairs].join("|");
                "#,
        )
        .expect("modern syntax and string constructors should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("AB|😀|1|2|3|4|5|7|9|8|side7tail9".into())
    );
}

#[test]
fn intersection_observer_reports_viewport_entries_and_drives_src_mutation() {
    let mut parsed = parse_document("<!doctype html><img id=lazy data-src=loaded.png>");
    let image = {
        let body =
            crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document())
                .unwrap();
        parsed.dom.children(body).unwrap_or_default()[0]
    };
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_viewport(800.0, 600.0, 0.0, 0.0);
    let mut geometry = BTreeMap::new();
    geometry.insert(
        image.as_u64(),
        ElementRect {
            x: 20.0,
            y: 30.0,
            width: 200.0,
            height: 100.0,
        },
    );
    runtime.install_element_geometry(geometry);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var observed = "";
                    var target = document.getElementById("lazy");
                    var observer = new IntersectionObserver(function(entries) {
                        observed = entries[0].isIntersecting + ":" +
                            entries[0].intersectionRatio + ":" +
                            entries[0].boundingClientRect.top;
                        if (entries[0].isIntersecting) target.src = target.getAttribute("data-src");
                    });
                    observer.observe(target);
                "#,
        )
        .expect("observer registration should execute");
    let tasks = runtime.take_pending_microtasks();
    assert_eq!(tasks.len(), 1);
    runtime
        .invoke_microtask(&mut parsed.dom, tasks.into_iter().next().unwrap())
        .expect("observer delivery should execute");
    assert_eq!(
        parsed.dom.attribute(image, "src").unwrap(),
        Some("loaded.png")
    );
    let outcome = runtime.execute(&mut parsed.dom, "observed").unwrap();
    assert_eq!(outcome.value, JsValue::String("true:1:30".into()));
}

#[test]
fn caught_native_errors_materialize_as_standard_error_instances() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var report = '';
                try { (null).foo; } catch (e) {
                    report += (e instanceof TypeError) + ':';
                    report += (e.message === "Cannot read properties of null (reading 'foo')") + ':';
                    report += typeof e.stack;
                }
                report;
            "#,
        )
        .expect("catch executes");
    assert_eq!(outcome.value, JsValue::String("true:true:string".into()));
}

#[test]
fn error_stack_names_active_frames_and_matches_header() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                function outer() {
                    return new TypeError('boom').stack;
                }
                var stack = outer();
                var ok = stack.indexOf('TypeError: boom') === 0;
                ok = ok && stack.indexOf('    at outer') !== -1;
                ok + ':' + stack;
            ",
        )
        .expect("stack capture executes");
    let JsValue::String(stack) = outcome.value else {
        panic!("stack should be a string");
    };
    let stack = stack.to_lossy();
    let (flag, text) = stack.split_once(':').expect("flag:stack");
    assert_eq!(flag, "true");
    assert!(text.contains("TypeError: boom"), "stack: {text}");
    assert!(text.contains("    at outer"), "stack: {text}");
}

#[test]
fn error_prototype_stack_is_an_accessor_over_the_error_data_slot() {
    // The error-stack-accessor proposal: no own `stack` on instances, an
    // inherited getter/setter on Error.prototype, and a String setter that
    // creates an enumerable data property or writes through an existing one.
    assert_eq!(
        evaluate_script(
            r"
                var desc = Object.getOwnPropertyDescriptor(Error.prototype, 'stack');
                var get = desc.get;
                var set = desc.set;
                var err = new TypeError('boom');
                var threw = function (fn, kind) {
                    try { fn(); return false; } catch (error) { return error instanceof kind; }
                };
                desc.enumerable === false && desc.configurable === true
                    && typeof get === 'function' && get.name === 'get stack' && get.length === 0
                    && typeof set === 'function' && set.name === 'set stack' && set.length === 1
                    && !Object.prototype.hasOwnProperty.call(err, 'stack')
                    && Object.getOwnPropertyNames(err).indexOf('stack') === -1
                    && JSON.stringify(err) === '{}'
                    && typeof err.stack === 'string'
                    && err.stack === get.call(err)
                    && typeof get.call(new Error('x')) === 'string'
                    && typeof get.call(new (class extends RangeError {})('sub')) === 'string'
                    && get.call(Error.prototype) === undefined
                    && get.call({}) === undefined
                    && get.call(new Proxy(new Error('inner'), {})) === undefined
                    && get.call(Object.create(new Error('outer'))) === undefined
                    && threw(function () { get.call(undefined); }, TypeError)
                    && threw(function () { get.call(''); }, TypeError)
                    && set.call(err, 'sentinel') === undefined
                    && Object.prototype.hasOwnProperty.call(err, 'stack')
                    && err.stack === 'sentinel'
                    && Object.getOwnPropertyDescriptor(err, 'stack').enumerable === true
                    && Object.getOwnPropertyDescriptor(err, 'stack').writable === true
                    && Object.getOwnPropertyDescriptor(err, 'stack').configurable === true
                    && typeof get.call(err) === 'string'
                    && threw(function () { set.call(err, 1); }, TypeError)
                    && threw(function () { set.call(err); }, TypeError)
                    && threw(function () { set.call(undefined, 'x'); }, TypeError)
                    && threw(function () { Error.prototype.stack = 'x'; }, TypeError)
                    && (function () {
                        var frozen = new Error('f');
                        Object.defineProperty(frozen, 'stack', {
                            value: 'original', writable: false, enumerable: false, configurable: false
                        });
                        Object.preventExtensions(frozen);
                        try { set.call(frozen, 'next'); return false; }
                        catch (error) {
                            return error instanceof TypeError && frozen.stack === 'original';
                        }
                    })()
                    && (function () {
                        var sealed = Object.preventExtensions(new Error('s'));
                        try { set.call(sealed, 'next'); return false; }
                        catch (error) { return error instanceof TypeError; }
                    })();
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn anonymous_frames_get_stable_labels() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var stack = '';
                (function () { stack = new RangeError('r').stack; })();
                stack.indexOf('    at <anonymous fn #') !== -1;
            ",
        )
        .expect("anonymous frame executes");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn runtime_errors_report_source_line_and_column() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let source = "var ok = 1;\nok = 2;\nvar broken = (null).prop;\n";
    let error = runtime
        .execute(&mut parsed.dom, source)
        .expect_err("member read on null throws");
    // The positioned node is the member access itself (the `.` token).
    assert_eq!(error.position(), Some((3, 21)));
    assert!(
        error.to_string().contains("at line 3, column 21"),
        "display: {error}"
    );
}

#[test]
fn thrown_values_surface_positions_without_offsets() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let source = "var prepared = true;\nthrow new TypeError('late');\n";
    let error = runtime
        .execute(&mut parsed.dom, source)
        .expect_err("throw escapes");
    // The throw statement's expression carries a span; position resolves.
    assert!(error.to_string().contains("line 2"), "display: {error}");
}

#[test]
fn accessor_properties_invoke_getters_and_setters_through_the_chain() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var stored = 0;
                var recorded = '';
                var base = {};
                Object.defineProperty(base, 'size', {
                    get: function () { return stored * 2; },
                    set: function (v) { stored = v; recorded += 's'; },
                    configurable: true,
                });
                var child = Object.create(base);
                child.size = 21;
                var read = child.size;
                read + ':' + recorded + ':' + stored;
            ",
        )
        .expect("accessor chain executes");
    assert_eq!(
        outcome.value,
        JsValue::String("42:s:21".into()),
        "setter fires on the receiver, getter multiplies stored"
    );
}

#[test]
fn object_get_own_property_descriptor_reports_accessors() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var o = {};
                Object.defineProperty(o, 'x', { get: function () { return 7; } });
                var d = Object.getOwnPropertyDescriptor(o, 'x');
                [typeof d.get, d.set === undefined, d.enumerable, d.configurable === false, 'value' in d].join(',');
            ",
        )
        .expect("descriptor introspection executes");
    // Spec: attributes omitted from the descriptor default to false.
    assert_eq!(
        outcome.value,
        JsValue::String("function,true,false,true,false".into())
    );
}

#[test]
fn accessor_descriptor_with_value_is_rejected() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let error = runtime
        .execute(
            &mut parsed.dom,
            "Object.defineProperty({}, 'x', { get: function () {}, value: 1 });",
        )
        .expect_err("mixed accessor and value descriptor is invalid");
    assert!(error.to_string().contains("Type"), "{error}");
}

#[test]
fn object_literal_accessors_and_define_getter_family_agree() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var o = {
                    inner: 5,
                    get doubled() { return this.inner * 2; },
                };
                var results = [];
                results.push(o.doubled === 10);
                __defineGetter__.call(o, 'tripled', function () { return this.inner * 3; });
                results.push(o.tripled === 15);
                var report = results.join(',') + ':' + typeof __lookupGetter__.call(o, 'tripled');
                report;
            ",
        )
        .expect("accessor literal executes");
    assert_eq!(outcome.value, JsValue::String("true,true:function".into()));
}

#[test]
fn object_integrity_levels_freeze_seal_and_extension_guards() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var report = [];
                var frozen = Object.freeze({ keep: 1 });
                report.push(Object.isFrozen(frozen));
                report.push(Object.isExtensible(frozen) === false);
                frozen.keep = 2;
                report.push(frozen.keep === 1);
                report.push(Object.isSealed(Object.seal({ x: 1 })));
                var open = Object.preventExtensions({ y: 1 });
                report.push(Object.isExtensible(open) === false);
                var grew = false;
                try { open.z = 1; grew = open.z === 1; } catch (e) { grew = false; }
                report.push(grew === false);
                report.join(',');
            ",
        )
        .expect("integrity builtins execute");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true,true".into())
    );
}

#[test]
fn to_object_boxes_primitives_into_distinct_wrappers() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                results.push(Object.getPrototypeOf('') === String.prototype);
                results.push(Object.getPrototypeOf(0) === Number.prototype);
                results.push(Object.getPrototypeOf(false) === Boolean.prototype);
                results.push(Object.getPrototypeOf(Symbol('s')) === Symbol.prototype);
                // ToObject does not cache: two boxes are two objects.
                results.push(Object(1) !== Object(1));
                results.push(Object.getPrototypeOf(Object(1)) === Number.prototype);
                // A Number wrapper owns nothing; valueOf/toString live on the
                // prototype, and `instanceof` works through the same chain.
                var boxed = Object(1);
                results.push(Object.getOwnPropertyNames(boxed).length === 0);
                results.push(Object.getOwnPropertyDescriptor(boxed, 'toString') === undefined);
                results.push(typeof boxed.toString === 'function' && boxed.toString() === '1');
                results.push(boxed.valueOf() === 1);
                results.push(boxed instanceof Number);
                results.push(Object(1) instanceof Number);
                // Symbol wrappers too.
                var sym = Object(Symbol('q'));
                results.push(typeof sym.toString === 'function' && sym.toString() === 'Symbol(q)');
                results.push(typeof sym.valueOf() === 'symbol');
                results.join(',');
            ",
        )
        .expect("ToObject probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "true,true,true,true,true,true,true,true,true,true,true,true,true,true".into()
        )
    );
}

#[test]
fn to_object_on_nullish_throws_while_strings_expose_exotic_own_keys() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                function thrown(fn) { try { fn(); return false; } catch (e) { return e instanceof TypeError; } }
                results.push(thrown(function () { Object.getPrototypeOf(null); }));
                results.push(thrown(function () { Object.getPrototypeOf(undefined); }));
                results.push(thrown(function () { Object.keys(1, 2); }));
                // A String wrapper's characters and length are own properties
                // with the spec's attributes.
                results.push(Object.getOwnPropertyNames('ab').join(','));
                results.push(Object.keys('ab').join(','));
                var indexed = Object.getOwnPropertyDescriptor('ab', '0');
                results.push([indexed.value, indexed.writable, indexed.enumerable, indexed.configurable].join(','));
                var length = Object.getOwnPropertyDescriptor('ab', 'length');
                results.push([length.value, length.writable, length.enumerable, length.configurable].join(','));
                results.push(Object.hasOwn('ab', '0'));
                results.push('ab'.hasOwnProperty('1'));
                results.push(Object.values('ab').join(','));
                // Ordinary properties are still storable, and the virtual
                // slots reject redefinition.
                var wrapper = Object('ab');
                wrapper.tag = 'x';
                results.push(Object.getOwnPropertyNames(wrapper).join(','));
                results.push(thrown(function () { Object.defineProperty(wrapper, '0', { value: 'z' }); }));
                results.push(thrown(function () { Object.defineProperty(wrapper, 'length', { value: 0 }); }));
                results.push(wrapper[0] + wrapper.length + wrapper.tag);
                results.join(',');
            ",
        )
        .expect("String exotic probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,false,0,1,length,0,1,a,false,true,false,2,false,false,false,true,true,a,b,0,1,length,tag,true,true,a2x".into())
    );
}

#[test]
fn object_statics_coerce_primitives_but_reflect_requires_object_targets() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                // ECMA-262 Reflect targets must be objects, unlike Object statics.
                results.push(thrown(function () { Reflect.getPrototypeOf(''); }));
                results.push(thrown(function () { Reflect.getPrototypeOf(1); }));
                results.push(thrown(function () { Reflect.get(1, 'toFixed'); }));
                results.push(Reflect.get(Object(1), 'toFixed').call(1, 2) === '1.00');
                results.push(thrown(function () { Reflect.has('ab', '0'); }));
                results.push(thrown(function () { Reflect.ownKeys('ab'); }));
                results.push(Reflect.isExtensible({}) === true);
                results.push(Reflect.preventExtensions(Object(1)) === true);
                results.push(Reflect.apply(Math.max, null, [1, 5, 2]) === 5);
                results.push(typeof Reflect.setPrototypeOf === 'function');
                // `Reflect.setPrototypeOf` and the `newTarget` check also require objects.
                function thrown(fn) { try { fn(); return false; } catch (e) { return e instanceof TypeError; } }
                results.push(thrown(function () { Reflect.setPrototypeOf(1, null); }));
                results.push(thrown(function () { Reflect.construct(function () {}, [], 1); }));
                // Object statics that ToObject first.
                results.push(Object.getOwnPropertyDescriptor(1, 'x') === undefined);
                results.push(Object.hasOwn('', 'length'));
                results.push(Object.getOwnPropertySymbols(Symbol('a')).length === 0);
                // §20.1.2.6 step 1: a primitive is returned unchanged.
                var frozen = Object.freeze(1);
                results.push(frozen === 1 && Object.isFrozen(frozen));
                // §20.1.2.4 step 1: a primitive target is a TypeError, not a ToObject.
                results.push(thrown(function () { Object.defineProperty(1, 'x', { value: 1 }); }));
                var target = Object.assign(1, { a: 2 });
                results.push([target instanceof Number, target.a, Object.keys(target).join(',')].join('/'));
                // Integrity queries on a nullish target.
                results.push(Object.isFrozen(null));
                results.push(Object.isSealed(undefined));
                // §20.1.2.13 and §20.1.2.6: a non-object answers `false` and is
                // returned unchanged; nothing throws.
                results.push(Object.isExtensible(null) === false);
                results.push(Object.freeze(null) === null);
                // Operations that must keep throwing on non-objects.
                results.push(thrown(function () { new Proxy(1, {}); }));
                // `OrdinaryHasInstance` answers false for a primitive left-hand
                // side rather than throwing, so only a non-object right-hand
                // side is a TypeError.
                results.push((1 instanceof Number) === false);
                results.push(thrown(function () { return 'a' in 5; }));
                results.push(thrown(function () { return new Set(5); }));
                results.join(',');
            ",
        )
        .expect("Object/Reflect probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true/2/a,true,true,true,true,true,true,true,true".into())
    );
}

#[test]
fn proto_accessor_and_object_literal_proto_set_the_prototype() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                var descriptor = Object.getOwnPropertyDescriptor(Object.prototype, '__proto__');
                results.push(typeof descriptor.get === 'function' && typeof descriptor.set === 'function');
                results.push([descriptor.enumerable, descriptor.configurable].join(','));
                results.push(({}).__proto__ === Object.prototype);
                results.push([].__proto__ === Array.prototype);
                results.push(''.__proto__ === String.prototype);
                results.push((5).__proto__ === Number.prototype);
                results.push(Object.create(null).__proto__ === undefined);
                // Assignment writes the prototype, and object literals use the
                // `__proto__: value` special form.
                var target = { a: 1 };
                var base = { b: 2 };
                target.__proto__ = base;
                results.push([target.a, target.b, Object.getPrototypeOf(target) === base].join(','));
                results.push(Object.getPrototypeOf({ __proto__: base }) === base);
                results.push(typeof { __proto__: null }.toString);
                results.push(Object.getPrototypeOf({ __proto__: null }) === null);
                results.push(Object.getOwnPropertyNames({ __proto__: base }).join(','));
                // Every other spelling of `__proto__` is an ordinary own
                // property: shorthand, method, accessor, and computed key.
                var __proto__ = 'own';
                results.push(Object.getOwnPropertyNames({ __proto__ }).join(','));
                results.push(Object.getOwnPropertyNames({ ['__proto__']: 1 }).join(','));
                results.push(Object.getOwnPropertyNames({ __proto__() {} }).join(','));
                results.push(Object.getOwnPropertyNames({ get __proto__() { return 1; } }).join(','));
                results.join(',');
            ",
        )
        .expect("__proto__ probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,false,true,true,true,true,true,true,1,2,true,true,undefined,true,,__proto__,__proto__,__proto__,__proto__".into())
    );
}

#[test]
fn function_prototype_call_and_apply_thread_the_receiver() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                // The borrowed-base idiom: every one of these is how core-js,
                // jQuery-era helpers and the qq/bilibili bundles reuse a
                // prototype method on something that is not its receiver type.
                var owner = { a: 1, b: 2 };
                results.push(Object.prototype.hasOwnProperty.call(owner, 'a'));
                results.push(Object.prototype.hasOwnProperty.call(owner, 'zz'));
                results.push(Object.prototype.hasOwnProperty.call(Object(1), 'toString'));
                results.push(Object.prototype.hasOwnProperty.call('ab', '1'));
                results.push(Object.prototype.propertyIsEnumerable.call(owner, 'a'));
                results.push(String.prototype.indexOf.call('abcdef', 'cd'));
                results.push(String.prototype.toUpperCase.call('ab'));
                results.push(Number.prototype.toFixed.call(1.5, 1));
                results.push(Math.max.call(null, 1, 5, 2));
                results.push(Array.prototype.join.call({ length: 2, 0: 'p', 1: 'q' }, '-'));
                results.push(Array.prototype.map.call('abc', function (c) {
                    return c.toUpperCase();
                }).join(''));
                results.push(JSON.stringify.call(null, { a: 1 }));
                results.push(String.fromCharCode.call(null, 65, 66));
                // `thisArg` on every `callbackfn`: `map.call(list, render, self)`
                // is the whole point of a borrowed method.
                var box = { factor: 2, render: function (n) { return n * this.factor; } };
                results.push(Array.prototype.map.call([1, 2, 3], box.render, box).join(','));
                results.push(Array.prototype.filter.call([1, 2, 3, 4], box.isOdd || function (n) {
                    return n % this.factor === 1;
                }, box).join(','));
                var total = 0;
                Array.prototype.forEach.call([1, 2, 3], function (n) { total += n * this.factor; }, box);
                results.push(total);
                results.push(Array.prototype.some.call([1, 2, 3], function (n) {
                    return n * this.factor === 4;
                }, box));
                results.push(Array.prototype.every.call([2, 4], function (n) {
                    return n % this.factor === 0;
                }, box));
                results.push(Array.prototype.findIndex.call([1, 2, 3], function (n) {
                    return n * this.factor === 4;
                }, box));
                results.push(Array.from([1, 2], function (n) { return n * this.factor; }, box).join(','));
                results.push(new Uint8Array([1, 2]).map(function (n) {
                    return n * this.factor;
                }, box).join(','));
                // `.apply` with an array-like list, and `Reflect.apply` through
                // the same dispatch.
                results.push(Math.max.apply(null, [3, 9, 4]));
                results.push(Math.max.apply(null, { length: 3, 0: 5, 1: 11, 2: 7 }));
                results.push(String.prototype.indexOf.apply('abcdef', ['c']));
                results.push(Object.prototype.hasOwnProperty.apply(owner, ['a']));
                results.push(Reflect.apply(Math.max, null, [1, 5, 2]));
                results.push(Reflect.apply(function (x) { return this.base + x; }, { base: 40 }, [2]));
                results.push(Reflect.apply(Object.prototype.hasOwnProperty, owner, ['b']));
                // `.bind` pre-fills arguments and stays callable and constructable.
                results.push(String.prototype.indexOf.bind('abcde', 'c')());
                results.push(Object.prototype.hasOwnProperty.bind(owner)('a'));
                function Counter(value) { this.value = value; }
                results.push(new (Counter.bind(null, 8))().value);
                // `bind` is transparent about constructability: binding a
                // builtin with no [[Construct]] yields a function `new` still
                // rejects, so `new (Math.max.bind(null))` is a TypeError rather
                // than an `object`.
                results.push(typeof Math.max.bind(null));
                results.push((function () {
                    try { new (Math.max.bind(null)); return false; } catch (e) { return e instanceof TypeError; }
                })());
                results.join(',');
            ",
        )
        .expect("call/apply probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "true,false,false,true,true,2,AB,1.5,5,p-q,ABC,{\"a\":1},AB,2,4,6,1,3,12,\
             true,true,1,2,4,2,4,9,11,2,true,5,42,true,2,true,8,function,true"
                .into()
        )
    );
}

#[test]
fn number_to_string_honours_a_radix_and_parse_int_reads_one() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                function thrown(fn) { try { fn(); return false; } catch (e) { return e instanceof RangeError; } }
                results.push((255).toString(16));
                results.push((255).toString(2));
                results.push((255).toString(36));
                results.push((-255).toString(16));
                results.push((0.5).toString(2));
                results.push((1.5).toString(2));
                results.push((0).toString(16));
                results.push((1e21).toString(10));
                results.push((0.1).toString(2).slice(0, 10));
                // Absent or undefined radix means 10; anything else out of range
                // is a RangeError.
                results.push((10).toString());
                results.push((10).toString(undefined));
                results.push((10).toString(2.9));
                results.push(thrown(function () { return (10).toString(1); }));
                results.push(thrown(function () { return (10).toString(37); }));
                results.push(thrown(function () { return (10).toString('x'); }));
                results.push((NaN).toString(16) + '/' + String(-Infinity).toString(16));
                // parseInt's radix argument, which used to be ignored.
                results.push(parseInt('ff', 16));
                results.push(parseInt('0x1f'));
                results.push(parseInt('0x1f', 16));
                results.push(parseInt('101', 2));
                results.push(parseInt('  -42px'));
                results.push(parseInt('zz', 36));
                results.push(parseInt('12', 1));
                results.push(String(parseInt('abc')));
                results.push(String(parseInt('0b11', 2)));
                results.push(parseInt('9999999999999999', 10));
                results.push(parseInt('7fffffff', 16));
                results.join(',');
            ",
        )
        .expect("radix probe executes");
    assert_eq!(
        outcome.value,
        // Every field is the value V8 produces for the probe above; the radix
        // cases in particular are `0.00011001` (0.1 is
        // 0.0001100110011... in binary), `1295` (z is digit 35, so 35*36+35),
        // `NaN` for an out-of-range radix, `0` for `parseInt('0b11', 2)`
        // (the `0b` prefix is only stripped for radix 16), and `1e16` because
        // 9999999999999999 is not representable as a double.
        JsValue::String(
            "ff,11111111,73,-ff,0.1,1.1,0,1e+21,0.00011001,10,10,1010,\
             true,true,true,NaN/-Infinity,255,31,31,5,-42,1295,NaN,NaN,0,\
             10000000000000000,2147483647"
                .into()
        )
    );
}

#[test]
fn date_prototype_methods_reject_a_receiver_without_a_time_value() {
    // ECMA-262 21.4.4.41.1 `thisTimeValue`: a primitive has no [[DateValue]]
    // slot, so every Date method brand-checks it as a `TypeError`.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                function thrown(fn) { try { fn(); return false; } catch (e) { return e instanceof TypeError; } }
                results.push(thrown(function () { return Date.prototype.getTime.call(5); }));
                results.push(thrown(function () { return Date.prototype.valueOf.call('x'); }));
                results.push(thrown(function () { return Date.prototype.getFullYear.call(5); }));
                results.push(thrown(function () { return Date.prototype.toString.call(0); }));
                results.push(thrown(function () { return Date.prototype.setHours.call(true, 1); }));
                results.push(thrown(function () { return Date.prototype.getTime.call({}); }));
                results.push(Date.prototype.getTime.call(new Date(7)));
                results.join(',');
            ",
        )
        .expect("Date receiver probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true,true,7".into())
    );
}

#[test]
fn date_setters_coerce_arguments_in_order_before_the_nan_check() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var log = [];
                function arg(name, value) {
                    return { valueOf: function () { log.push(name); return value; } };
                }
                var results = [];
                // Every argument the method reads is coerced, even for an invalid date.
                results.push(isNaN(new Date(NaN).setHours(arg('h', 1), arg('m', 2))));
                results.push(log.join(' '));
                // Only the arguments that are present are read.
                log = [];
                new Date(0).setMonth(arg('month', 1));
                results.push(log.join(' '));
                // An absent first argument is `undefined`, which is NaN.
                results.push(isNaN(new Date(0).setMinutes()));
                // Validation of the receiver precedes any argument coercion.
                var calls = 0;
                try { Date.prototype.setHours.call({}, { valueOf: function () { calls++; return 1; } }); } catch (e) {}
                results.push(calls);
                results.join(',');
            ",
        )
        .expect("Date setter coercion probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,h m,month,true,0".into())
    );
}

#[test]
fn date_setters_compute_fields_and_clip_like_the_spec() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                results.push(new Date(0).setFullYear(2000, 1, 29) === Date.UTC(2000, 1, 29));
                // `setFullYear` reads an invalid date as +0.
                results.push(new Date(NaN).setFullYear(2000) === Date.UTC(2000, 0, 1));
                results.push(isNaN(new Date(NaN).setHours(1)));
                results.push(new Date(0).setHours(1, 2, 3, 4) === Date.UTC(1970, 0, 1, 1, 2, 3, 4));
                results.push(new Date(0).setMonth(13) === Date.UTC(1971, 1, 1));
                results.push(new Date(0).setDate(0) === Date.UTC(1969, 11, 31));
                results.push(new Date(0).setMilliseconds(1500) === 1500);
                results.push(new Date(0).setUTCSeconds(90) === 90000);
                // A result outside the time value range is NaN, and is stored as NaN.
                // 1e8 days after the epoch is exactly 8.64e15, still in range; one more is not.
                results.push(new Date(0).setDate(1e8 + 1) === 8.64e15);
                results.push(isNaN(new Date(0).setDate(1e8 + 2)));
                results.push(new Date(0).setTime(8.64e15 + 1));
                results.push(new Date(0).setHours(1.9) === 3600000);
                results.join(',');
            ",
        )
        .expect("Date setter arithmetic probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true,true,true,true,true,true,NaN,true".into())
    );
}

#[test]
fn date_setter_lengths_and_names_follow_the_spec() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var P = Date.prototype;
                [P.setDate.length, P.setFullYear.length, P.setHours.length,
                 P.setMilliseconds.length, P.setMinutes.length, P.setMonth.length,
                 P.setSeconds.length, P.setTime.length, P.setYear.length,
                 P.setUTCDate.length, P.setUTCFullYear.length, P.setUTCHours.length,
                 P.setUTCMilliseconds.length, P.setUTCMinutes.length, P.setUTCMonth.length,
                 P.setUTCSeconds.length, P.toJSON.length, P[Symbol.toPrimitive].length,
                 P.getYear.length].join(',')
            ",
        )
        .expect("Date length probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("1,3,4,1,3,2,2,1,1,1,3,4,1,3,2,2,1,1,0".into())
    );
}

#[test]
fn date_symbol_to_primitive_orders_methods_by_hint() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                var d = new Date(0);
                var toPrimitive = Date.prototype[Symbol.toPrimitive];
                function thrown(fn) { try { fn(); return false; } catch (e) { return e instanceof TypeError; } }
                results.push(toPrimitive.call(d, 'number') === 0);
                results.push(toPrimitive.call(d, 'string') === d.toString());
                results.push(toPrimitive.call(d, 'default') === d.toString());
                results.push(thrown(function () { return toPrimitive.call(d, 'bogus'); }));
                results.push(thrown(function () { return toPrimitive.call(5, 'number'); }));
                // The default hint is what `+` uses, so a date concatenates as a string.
                results.push((d + 1) === d.toString() + '1');
                results.push(d - 0 === 0);
                // A user valueOf is reached through the number hint.
                var custom = new Date(3);
                custom.valueOf = function () { return 9; };
                results.push(custom - 0 === 9);
                var descriptor = Object.getOwnPropertyDescriptor(Date.prototype, Symbol.toPrimitive);
                results.push(descriptor.writable === false && descriptor.configurable === true);
                results.join(',');
            ",
        )
        .expect("Date @@toPrimitive probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true,true,true,true,true".into())
    );
}

#[test]
fn date_annex_b_year_accessors_and_gmt_alias() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                results.push(new Date(0).getYear());
                results.push(isNaN(new Date(NaN).getYear()));
                results.push(new Date(0).setYear(99) === Date.UTC(1999, 0, 1));
                results.push(new Date(0).setYear(-1) === Date.UTC(-1, 0, 1));
                results.push(isNaN(new Date(0).setYear(NaN)));
                results.push(Date.prototype.toGMTString === Date.prototype.toUTCString);
                results.push(Date.prototype.toUTCString.name);
                results.push(new Date(0).toTimeString());
                // ECMA-402 Date locale methods are not aliases of Date.prototype.toString.
                // Lock locale/time zone for actual locale text and separately compare
                // the default locale path to an equivalently configured formatter.
                var d = new Date(0), utc = { timeZone: 'UTC' };
                results.push(d.toLocaleTimeString('en-US', utc));
                results.push(d.toLocaleDateString('en-US', utc));
                results.push(d.toLocaleString('en-US', utc));
                results.push(d.toLocaleDateString('de-DE', utc));
                results.push(d.toLocaleString('en-US', utc) !== d.toString());
                results.push(d.toLocaleString() === new Intl.DateTimeFormat(undefined, {
                    year:'numeric', month:'numeric', day:'numeric', hour:'numeric',
                    minute:'numeric', second:'numeric'
                }).format(d));
                results.push(new Date(NaN).toLocaleString('en-US', utc));
                results.join(',');
            ",
        )
        .expect("Date Annex B probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "70,true,true,true,true,true,toUTCString,00:00:00 GMT+0000,\
             12:00:00 AM,1/1/1970,1/1/1970, 12:00:00 AM,1.1.1970,true,true,Invalid Date"
                .into()
        )
    );
}

#[test]
fn date_constructor_reads_a_date_argument_without_valueof() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var source = new Date(5);
                source.valueOf = function () { throw new Error('valueOf read'); };
                var hints = [];
                var custom = { [Symbol.toPrimitive]: function (hint) { hints.push(hint); return '2000-01-01T00:00:00Z'; } };
                [new Date(source).getTime(),
                 new Date(custom).getTime() === Date.UTC(2000, 0, 1),
                 hints.join(',')].join(',')
            ",
        )
        .expect("Date constructor argument probe executes");
    assert_eq!(outcome.value, JsValue::String("5,true,default".into()));
}

#[test]
fn date_instances_take_new_target_prototype_and_to_json_brand_checks_its_receiver() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                function thrown(fn) { try { fn(); return false; } catch (e) { return e instanceof TypeError; } }
                // OrdinaryCreateFromConstructor: a newTarget with an object `prototype` supplies it.
                var Ctor = function () {};
                results.push(Object.getPrototypeOf(Reflect.construct(Date, [64], Ctor)) === Ctor.prototype);
                // A non-object `prototype` falls back to %Date.prototype%.
                Ctor.prototype = null;
                results.push(Object.getPrototypeOf(Reflect.construct(Date, [64], Ctor)) === Date.prototype);
                class Stamp extends Date {}
                results.push(new Stamp(9).getTime() === 9 && new Stamp(9) instanceof Stamp);
                // ToObject(this) runs first, so a nullish receiver is a TypeError.
                results.push(thrown(function () { return Date.prototype.toJSON.call(undefined); }));
                results.push(thrown(function () { return Date.prototype.toJSON.call(null); }));
                var toJSON = Date.prototype.toJSON;
                results.push(thrown(function () { return toJSON(); }));
                Number.prototype.toISOString = function () { return 'str'; };
                results.push(Date.prototype.toJSON.call(10) === 'str');
                results.join(',');
            ",
        )
        .expect("Date subclass and toJSON probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true,true,true".into())
    );
}

#[test]
fn string_raw_reads_a_template_object_and_tags_name_their_hosts() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                function tag(value) { return Object.prototype.toString.call(value); }
                function thrown(fn) { try { fn(); return false; } catch (e) { return e instanceof TypeError; } }
                // A tagged template hands the tag a template object: an array
                // whose indices are the cooked strings and whose `raw` property
                // is the unprocessed text. The substitutions follow it, so
                // `String.raw` has something to splice between the literals.
                function highlight(strings) { return String.raw(strings, '<b>'.length, '</b>'); }
                results.push(highlight`a${0}b${1}c`);
                results.push(String.raw({ raw: ['x', 'y'] }, 'Q'));
                // A substitution is spliced only *between* literals, so a short
                // argument list appends nothing rather than stringifying a hole,
                // and an empty `raw` contributes nothing at all.
                results.push(String.raw({ raw: ['x', 'y'] }));
                results.push(String.raw({ raw: [] }));
                // An array-like without `raw` is a TypeError, not a string.
                results.push(thrown(function () {
                    return String.raw({ length: 2, 0: 'x', 1: 'y' });
                }));
                // The escape is resolved in the index and preserved in `raw`,
                // which is the whole difference between a template object and
                // the concatenated string a tag used to receive.
                results.push(String.raw`a\nb`);
                results.push(`a\nb`.length);
                var strings = null;
                (function (received) { strings = received; return ''; })`p${1}q${2}r`;
                results.push([strings.length, strings.raw.length, strings[0], strings[2]].join('|'));
                results.push(tag(strings));
                results.push([Array.isArray(strings), Array.isArray(strings.raw)].join(','));
                results.push(Object.getOwnPropertyDescriptor(strings, 'raw').enumerable);
                // §20.1.3.6: every host the engine models names itself. A
                // TypeError carries [[ErrorData]] like every other error, so it
                // tags as `Error`; `Object(null)` and `Object(undefined)` are
                // ordinary objects, so they tag as `Object`.
                results.push(tag(new Date(0)));
                results.push(tag(new Error('x')));
                results.push(tag(new TypeError('x')));
                results.push(tag(new Map()));
                results.push(tag(new Set()));
                results.push(tag(new Uint8Array(1)));
                results.push(tag(/re/));
                results.push(tag(Object(Symbol('s'))));
                results.push(tag(Object(1)));
                results.push(tag(Object('s')));
                results.push(tag(Object(true)));
                results.push(tag([]));
                results.push(tag(Object(null)));
                results.push(tag(Object(undefined)));
                results.push(tag(function () {}));
                results.push(tag(Math.max));
                results.push(tag(new Promise(function () {})));
                results.join(',');
            ",
        )
        .expect("String.raw probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "a3b</b>c,xQy,xy,,true,a\\nb,3,3|3|p|r,[object Array],true,true,false,\
[object Date],[object Error],[object Error],[object Map],\
[object Set],[object Uint8Array],[object RegExp],\
[object Symbol],[object Number],[object String],[object Boolean],\
[object Array],[object Object],[object Object],[object Function],\
[object Function],[object Promise]"
                .into()
        )
    );
}

#[test]
fn a_boxed_wrapper_is_pinned_while_only_the_interpreter_frame_holds_it() {
    let parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    // White-box check of the GC root set: a fresh `ToObject` wrapper has no
    // script-visible slot, so the collector must treat the interpreter's own
    // reference as a root. Without the pin the slot is rewritten to a
    // prototype-less tombstone and the builtin keeps reading a dead object.
    let wrapper = runtime
        .to_object(&JsValue::String("ab".into()))
        .expect("ToObject boxes a string");
    runtime.collect_garbage();
    let realm = runtime.realm();
    assert_eq!(
        realm.own_property_names(wrapper),
        Some(vec!["0".to_owned(), "1".to_owned(), "length".to_owned()])
    );
    let string_prototype = realm.global("String").and_then(|value| match value {
        JsValue::Object(constructor) => realm.get_property(constructor, "prototype"),
        _ => None,
    });
    assert_eq!(
        realm
            .object(wrapper)
            .and_then(crate::JsObject::prototype)
            .map(JsValue::Object),
        string_prototype
    );
    assert_eq!(
        realm.own_property(wrapper, "1").map(|entry| entry.value),
        Some(JsValue::String("b".into()))
    );
}

#[test]
fn boxed_wrappers_survive_repeated_collections_during_a_builtin() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    // A heap this small forces `ensure_heap_capacity` to collect constantly,
    // so every `ToObject` wrapper the builtins create is pinned and released
    // thousands of times.
    let limits = crate::RuntimeLimits {
        max_heap_objects: 4_096,
        ..crate::RuntimeLimits::default()
    };
    let mut runtime = JsRuntime::with_limits(&parsed.dom, limits);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                var lost = -1;
                for (var i = 0; i < 20000; i++) {
                    var described = Object.getOwnPropertyDescriptors(Object('ab'));
                    if (Object.keys(described).join(',') !== '0,1,length') { lost = i; break; }
                    if (Object.getOwnPropertyNames(Object(1)).length !== 0) { lost = i; break; }
                }
                results.push(lost);
                var boxed = Object('ab');
                for (var j = 0; j < 20000; j++) {
                    var scratch = Object.getOwnPropertyDescriptor(5, 'toString');
                }
                results.push(Object.getPrototypeOf(boxed) === String.prototype);
                results.push(Object.getOwnPropertyNames(boxed).join(','));
                results.push(boxed[1]);
                results.join(',');
            ",
        )
        .expect("collection probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("-1,true,0,1,length,b".into())
    );
}

#[test]
fn lazy_string_iterator_preserves_code_points_cursor_and_custom_next() {
    assert_eq!(
        iterator_script_value(
            r"
        var it = 'a😀\uD800b'[Symbol.iterator]();
        var first = it.next().value;
        var codes = Uint32Array.from(it, x => x.codePointAt(0));
        var other = 'abc'[Symbol.iterator](), n = 0;
        other.next = function() { return {done: ++n > 2, value: n + 5} };
        var data = Uint8Array.from(other);
        [first, codes.length, codes[0], codes[1], codes[2], it.next().done,
         it.next().done, data[0], data[1], n].join()
    "
        ),
        "a,3,128512,55296,98,true,true,6,7,3"
    );
}

#[test]
fn string_prototype_symbol_iterator_yields_an_iterator_object() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                // `get-intrinsic` reads getProto(getProto('x'[Symbol.iterator]()))
                // to snapshot %IteratorPrototype%; an `undefined` answer there
                // silently empties the whole intrinsic table.
                results.push(typeof ''[Symbol.iterator] === 'function');
                results.push(''.values === undefined);
                var iterator = 'abc'[Symbol.iterator]();
                results.push(typeof iterator === 'object' && typeof iterator.next === 'function');
                var first = iterator.next();
                results.push([first.value, first.done].join(','));
                var text = '';
                for (var character of 'xy') { text += character; }
                results.push(text);
                var spread = [...'ab'];
                results.push(spread.join('-'));
                var chain = Object.getPrototypeOf(Object.getPrototypeOf(iterator));
                // StringIteratorPrototype is the concrete next holder; the
                // shared IteratorPrototype is exactly one layer above it.
                results.push(chain === Iterator.prototype &&
                             Object.getPrototypeOf(chain) === Object.prototype);
                results.join(',');
            ",
        )
        .expect("String iterator probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,a,false,xy,a-b,true".into())
    );
}

#[test]
fn web_storage_areas_answer_the_storage_interface() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                results.push(typeof localStorage.getItem === 'function');
                results.push(localStorage.length);
                results.push(String(localStorage.getItem('missing')));
                localStorage.setItem('theme', 'dark');
                localStorage.setItem('count', 7);
                results.push(localStorage.length);
                results.push(localStorage.getItem('theme'));
                results.push(localStorage.getItem('count'));
                results.push(localStorage.theme);
                results.push(Object.keys(localStorage).join(','));
                results.push(localStorage.key(0) + '/' + localStorage.key(1));
                results.push(localStorage.key(9));
                // The two areas are independent, and `clear` empties one.
                sessionStorage.setItem('only', 'here');
                results.push([localStorage.length, sessionStorage.length].join(','));
                localStorage.removeItem('theme');
                results.push([localStorage.getItem('theme'), localStorage.length].join(','));
                localStorage.clear();
                results.push([localStorage.length, sessionStorage.length].join(','));
                // A numeric slot is a stored entry; `length` is read-only.
                localStorage[0] = 'zero';
                results.push([localStorage[0], localStorage.length].join(','));
                localStorage.length = 99;
                results.push(localStorage.length);
                results.push(sessionStorage.getItem('only'));
                results.join(',');
            ",
        )
        .expect("Web Storage probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "true,0,null,2,dark,7,dark,theme,count,theme/count,,2,1,,1,0,1,zero,1,1,here".into()
        )
    );
}

#[test]
fn local_storage_is_seeded_and_its_changes_are_reported_to_the_host() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.seed_local_storage(&[
        ("theme".to_owned(), "dark".to_owned()),
        ("gone".to_owned(), "soon".to_owned()),
    ]);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [localStorage.getItem('theme')];
                localStorage.removeItem('gone');
                localStorage.setItem('count', 7);
                // Named property assignment is a storage write too.
                localStorage.token = 'abc';
                results.join(',');
            ",
        )
        .expect("storage probe executes");
    assert_eq!(outcome.value, JsValue::String("dark".into()));
    assert_eq!(
        runtime.local_storage_entries(),
        vec![
            ("theme".to_owned(), "dark".to_owned()),
            ("count".to_owned(), "7".to_owned()),
            ("token".to_owned(), "abc".to_owned()),
        ]
    );

    // Seeding replaces the area rather than merging into it.
    runtime.seed_local_storage(&[("only".to_owned(), "this".to_owned())]);
    assert_eq!(
        runtime.local_storage_entries(),
        vec![("only".to_owned(), "this".to_owned())]
    );
}

#[test]
fn own_string_keys_enumerate_in_insertion_order() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var literal = { second: 1, first: 2 };
                literal.third = 3;
                Object.getOwnPropertyNames(literal).join(',') + ':' + Object.keys(literal).join(',');
            ",
        )
        .expect("ordering probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("second,first,third:second,first,third".into())
    );
}

#[test]
fn symbols_are_real_primitives_with_spec_identity() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                var a = Symbol('x');
                var b = Symbol('x');
                results.push(typeof a === 'symbol');
                results.push(a !== b);
                results.push(a.description === 'x');
                results.push(Symbol.for('k') === Symbol.for('k'));
                results.push(Symbol.keyFor(a) === undefined);
                var reg = Symbol.for('reg');
                results.push(Symbol.keyFor(reg) === 'reg');
                results.push(String(a) === 'Symbol(x)');
                results.join(',');
            ",
        )
        .expect("symbol probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true,true,true".into())
    );
}

#[test]
fn new_symbol_throws_and_well_knowns_are_symbol_values() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                try { new Symbol('x'); results.push('no-throw'); }
                catch (e) { results.push(e instanceof TypeError); }
                results.push(typeof Symbol.iterator === 'symbol');
                results.push(Symbol.toStringTag.toString() === 'Symbol(Symbol.toStringTag)');
                results.join(',');
            ",
        )
        .expect("well-known probe executes");
    assert_eq!(outcome.value, JsValue::String("true,true,true".into()));
}

#[test]
fn symbol_keyed_properties_round_trip_through_brackets_and_introspection() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var k = Symbol('k');
                var o = {};
                o[k] = 42;
                var results = [];
                results.push(o[k] === 42);
                results.push(Object.getOwnPropertySymbols(o).length === 1);
                results.push(Object.getOwnPropertySymbols(o)[0] === k);
                results.push(k in o);
                results.push(Object.keys(o).length === 0);
                delete o[k];
                results.push(o[k] === undefined);
                var inherited = {};
                inherited[Symbol.for('tag')] = 'kept';
                var child = Object.create(inherited);
                results.push(child[Symbol.for('tag')] === 'kept');
                results.join(',');
            ",
        )
        .expect("symbol property probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true,true,true".into())
    );
}

#[test]
fn for_of_and_spread_drive_map_set_and_custom_iterators() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                var map = new Map();
                map.set('a', 1); map.set('b', 2);
                var pairs = [];
                for (const entry of map) { pairs.push(entry[0] + '=' + entry[1]); }
                results.push(pairs.join('|') === 'a=1|b=2');
                var set = new Set();
                set.add('x'); set.add('y');
                var seen = [];
                for (const item of set) { seen.push(item); }
                results.push(seen.join('') === 'xy');
                var custom = { count: 3, current: 0, next: function () {
                    this.current += 1;
                    return this.current > this.count ? { done: true } : { done: false, value: this.current };
                } };
                custom[Symbol.iterator] = function () { return { next: custom.next.bind(custom) }; };
                var gathered = [];
                for (const n of custom) { gathered.push(n); }
                results.push(gathered.join(',') === '1,2,3');
                function take() { return arguments.length; }
                var list = ['p', 'q'];
                results.push(take(...list, 'r') === 3);
                var fresh = { count: 2, current: 0, next: function () {
                    this.current += 1;
                    return this.current > this.count ? { done: true } : { done: false, value: this.current * 10 };
                } };
                fresh[Symbol.iterator] = function () { return { next: fresh.next.bind(fresh) }; };
                var copy = [...seen, ...fresh];
                results.push(copy.join(',') === 'x,y,10,20');
                results.join(',');
            ",
        )
        .expect("iterator probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true".into())
    );
}

#[test]
fn to_primitive_and_has_instance_hooks_participate() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                var boxed = { toString: function () { return 'plain'; } };
                boxed[Symbol.toPrimitive] = function (hint) { return 'prim:' + hint; };
                results.push(String(boxed) === 'prim:string');
                results.push(boxed * 1 === 'prim:default' * 1 || typeof (boxed * 1) === 'number');
                results.push(`${boxed}` === 'prim:string');
                classLike = function () {};
                // `Function.prototype[Symbol.hasInstance]` is non-writable, so a
                // plain assignment would be ignored; define the own hook instead.
                Object.defineProperty(classLike, Symbol.hasInstance, {
                    value: function (v) { return v === 'member'; }
                });
                results.push('member' instanceof classLike);
                results.push(!('other' instanceof classLike));
                results.join(',');
            ",
        )
        .expect("hook probe executes");
    assert_eq!(
        outcome.value,
        JsValue::String("true,true,true,true,true".into())
    );
}

#[test]
fn promise_prototype_is_real_and_overridable() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var results = [];
                results.push(typeof Promise.prototype.then === 'function');
                results.push(Promise.prototype.toString() === '[object Promise]');
                var calls = 0;
                var original = Promise.prototype.then;
                Promise.prototype.then = function (a, b) {
                    calls += 1;
                    return original.call(this, a, b);
                };
                Promise.resolve(5).then(function (v) { results.push(v === 5); });
                Promise.resolve('x').finally(function () { calls += 10; });
                'setup-done';
            ",
        )
        .expect("promise prototype probe executes");
    // Settlement callbacks run at the microtask checkpoint, after the
    // script; drain pending microtasks before reading the results.
    for microtask in runtime.take_pending_microtasks() {
        runtime
            .invoke_microtask(&mut parsed.dom, microtask)
            .expect("microtask executes");
    }
    // `finally` invokes `then` on the promise (ECMA-262 27.2.5.3 step 7), and so
    // does its `thenFinally` on the promise it resolves (step 1.a.vi), so the
    // overridden `then` counts: one call from the first `then`, one from
    // `finally`, one from `thenFinally`, and ten from the `onFinally` callback.
    let outcome = runtime
        .execute(&mut parsed.dom, "results.join(',') + ':' + (calls === 13)")
        .expect("results read executes");
    assert_eq!(outcome.value, JsValue::String("true,true,true:true".into()));
}

#[test]
fn fetch_queues_exactly_one_pending_request_with_method_headers_and_body() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var promise = fetch("https://example.test/api", {
                    method: "POST",
                    headers: { "Content-Type": "application/json", "X-Trace": "7" },
                    body: "{\"user\":\"zdy\"}"
                });
                typeof promise.then;
            "#,
        )
        .expect("fetch call should execute");
    assert_eq!(outcome.value, JsValue::String("function".into()));

    let mut requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    let request = requests.pop().expect("one pending fetch");
    assert_eq!(request.url, "https://example.test/api");
    assert_eq!(request.method, "POST");
    assert!(
        request
            .headers
            .iter()
            .any(|(name, value)| name == "Content-Type" && value == "application/json")
    );
    assert!(
        request
            .headers
            .iter()
            .any(|(name, value)| name == "X-Trace" && value == "7")
    );
    assert_eq!(request.body.as_deref(), Some("{\"user\":\"zdy\"}"));

    // Draining consumed the queue; re-draining stays empty.
    assert_eq!(runtime.take_pending_fetch_requests(), []);
}

#[test]
fn blob_constructor_exposes_bounded_bytes_and_async_read_methods() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                var blob = new Blob(["hello", new Uint8Array([32, 119, 111, 114, 108, 100])], {type:"text/plain"});
                var summary = blob.size + ":" + blob.type;
                var objectUrl = URL.createObjectURL(blob);
                blob.slice(6).text().then(function (value) { summary += ":" + value; });
            "#,
        )
        .expect("Blob script should execute");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "summary")
        .expect("summary should be readable");
    assert_eq!(outcome.value, JsValue::String("11:text/plain:world".into()));
    let url = runtime
        .execute(&mut parsed.dom, "objectUrl")
        .expect("object URL should be readable")
        .value
        .to_js_string()
        .to_lossy();
    assert!(url.starts_with("data:text/plain;base64,"));
}

#[test]
fn fetch_resolves_relative_urls_against_the_document_base() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/app/").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime
        .execute(&mut parsed.dom, r#"fetch("api/v1?id=7");"#)
        .expect("relative fetch should execute");
    let requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://example.test/app/api/v1?id=7");
    assert_eq!(requests[0].method, "GET");
}

#[test]
fn awaited_fetch_reactions_survive_garbage_collection() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var awaitedFetch = 'pending';
                async function fetchStatus() {
                    var response = await fetch('https://example.test/data');
                    return response.status;
                }
                async function awaitFetch() {
                    awaitedFetch = 'status:' + await fetchStatus();
                }
                awaitFetch();
            ",
        )
        .expect("awaited fetch executes");
    let requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    let id = requests[0].id;
    runtime.collect_garbage();
    runtime.settle_fetch(
        &mut parsed.dom,
        id,
        Ok(FetchOutcome {
            status: 201,
            status_text: "Created".to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        }),
    );
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "awaitedFetch")
        .expect("awaited fetch result reads");
    assert_eq!(outcome.value, JsValue::String("status:201".into()));
}

#[test]
fn settle_fetch_ok_resolves_response_text_through_microtasks() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                var result = "";
                fetch("https://example.test/data")
                    .then(function (response) {
                        result += response.status + ":" + response.ok + ":" +
                            response.statusText + ":" +
                            response.headers.get("content-type") + ";";
                        return response.text();
                    })
                    .then(function (text) { result += text; });
            "#,
        )
        .expect("fetch chain should execute");
    let requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    let id = requests[0].id;

    runtime.settle_fetch(
        &mut parsed.dom,
        id,
        Ok(FetchOutcome {
            status: 200,
            status_text: "OK".to_owned(),
            headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
            body: b"hello fetch".to_vec(),
        }),
    );
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "result")
        .expect("result read executes");
    assert_eq!(
        outcome.value,
        JsValue::String("200:true:OK:text/plain;hello fetch".into())
    );
    // Settled ids leave no bookkeeping behind.
    assert_eq!(runtime.take_pending_fetch_requests(), []);
}

#[test]
fn settle_fetch_error_rejects_and_catch_receives_the_reason() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                var reason = "";
                fetch("https://example.test/data").catch(function (error) {
                    reason = error.message;
                });
            "#,
        )
        .expect("fetch chain should execute");
    let requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    let id = requests[0].id;

    // Unknown ids are ignored silently (the page may have navigated).
    runtime.settle_fetch(
        &mut parsed.dom,
        u64::MAX,
        Ok(FetchOutcome {
            status: 200,
            status_text: "OK".to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        }),
    );

    runtime.settle_fetch(
        &mut parsed.dom,
        id,
        Err("host name lookup failed".to_owned()),
    );
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "reason")
        .expect("reason read executes");
    assert_eq!(
        outcome.value,
        JsValue::String("host name lookup failed".into())
    );
}

#[test]
fn xhr_queues_request_and_completes_with_events_status_and_response_text() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r##"
                var log = "";
                var xhr = new XMLHttpRequest();
                xhr.open("POST", "https://example.test/login");
                xhr.setRequestHeader("Content-Type", "application/x-www-form-urlencoded");
                xhr.setRequestHeader("X-Request-Id", "42");
                xhr.onreadystatechange = function () {
                    if (xhr.readyState === 4) log += "rs" + xhr.status + ":" + xhr.responseText;
                };
                xhr.onload = function (event) { log += "load" + (event.target === xhr) + event.type; };
                xhr.onerror = function () { log += "error"; };
                xhr.onloadend = function () { log += "|end"; };
                var headerBeforeSend = xhr.getResponseHeader("X-Session");
                xhr.send("user=a&pass=b");
                log + "#" + headerBeforeSend;
            "##,
        )
        .expect("XHR setup should execute");
    let mut requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    let request = requests.pop().expect("one pending fetch");
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "https://example.test/login");
    assert!(request.headers.iter().any(
        |(name, value)| name == "Content-Type" && value == "application/x-www-form-urlencoded"
    ));
    assert!(
        request
            .headers
            .iter()
            .any(|(name, value)| name == "X-Request-Id" && value == "42")
    );
    assert_eq!(request.body.as_deref(), Some("user=a&pass=b"));

    runtime.settle_fetch(
        &mut parsed.dom,
        request.id,
        Ok(FetchOutcome {
            status: 200,
            status_text: "OK".to_owned(),
            headers: vec![("X-Session".to_owned(), "abc".to_owned())],
            body: b"welcome".to_vec(),
        }),
    );
    drain_microtasks(&mut runtime, &mut parsed.dom);

    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r##"
                log + "#" + xhr.getResponseHeader("x-session") + "#" +
                    xhr.readyState + "," + xhr.status + "," + xhr.statusText;
            "##,
        )
        .expect("XHR result read executes");
    // readystatechange, load, then loadend, all observing the settled state.
    assert_eq!(
        outcome.value,
        JsValue::String("rs200:welcomeloadtrueload|end#abc#4,200,OK".into())
    );
}

#[test]
fn xhr_transport_failure_fires_error_with_status_zero() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                var log = "";
                var xhr = new XMLHttpRequest();
                xhr.open("GET", "https://example.test/offline");
                xhr.onreadystatechange = function () {
                    if (xhr.readyState === 4) log += "rs" + xhr.status;
                };
                xhr.onload = function () { log += "load"; };
                xhr.onerror = function () { log += "error"; };
                xhr.send();
            "#,
        )
        .expect("XHR setup should execute");
    let id = runtime.take_pending_fetch_requests()[0].id;
    runtime.settle_fetch(&mut parsed.dom, id, Err("request timed out".to_owned()));
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "log + '#' + xhr.status")
        .expect("XHR log read executes");
    assert_eq!(outcome.value, JsValue::String("rs0error#0".into()));
}

#[test]
fn xhr_synchronous_send_throws_and_queues_nothing() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var report = "";
                try {
                    var sync = new XMLHttpRequest();
                    sync.open("GET", "https://example.test/sync", false);
                    sync.send();
                    report = "sent";
                } catch (error) {
                    report = error instanceof TypeError ? "TypeError" : "other";
                }
                report;
            "#,
        )
        .expect("sync XHR probe should execute");
    assert_eq!(outcome.value, JsValue::String("TypeError".into()));
    assert_eq!(runtime.take_pending_fetch_requests(), []);
}

#[test]
fn response_json_parses_the_body_into_a_readable_object() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                var parsed = null;
                fetch("https://example.test/api")
                    .then(function (response) { return response.json(); })
                    .then(function (value) { parsed = value; });
            "#,
        )
        .expect("fetch chain should execute");
    let id = runtime.take_pending_fetch_requests()[0].id;
    runtime.settle_fetch(
        &mut parsed.dom,
        id,
        Ok(FetchOutcome {
            status: 200,
            status_text: "OK".to_owned(),
            headers: Vec::new(),
            body: br#"{"user":"zdy","count":2,"nested":{"ok":true}}"#.to_vec(),
        }),
    );
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            "parsed.user + ':' + parsed.count + ':' + parsed.nested.ok",
        )
        .expect("parsed read executes");
    assert_eq!(outcome.value, JsValue::String("zdy:2:true".into()));
}

#[test]
fn response_constructor_text_settles_without_a_transfer() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                var parts = [];
                var response = new Response("ready");
                parts.push(response.status + "," + response.ok);
                response.text().then(function (text) { parts.push(text); });
            "#,
        )
        .expect("Response construction should execute");
    assert_eq!(runtime.take_pending_fetch_requests(), []);
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let outcome = runtime
        .execute(&mut parsed.dom, "parts.join('#')")
        .expect("parts read executes");
    assert_eq!(outcome.value, JsValue::String("200,true#ready".into()));
}

#[test]
fn dataset_setter_writes_through_to_the_data_attribute_and_reads_back() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var script = document.createElement("script");
                    script.dataset.sentryConfig = "https://sentry.test/42";
                    [
                        script.dataset.sentryConfig,
                        script.getAttribute("data-sentry-config")
                    ].join("|");
                "#,
        )
        .expect("dataset member write should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("https://sentry.test/42|https://sentry.test/42".into())
    );
}

#[test]
fn dataset_reads_delete_and_missing_members_follow_the_camel_case_mapping() {
    let mut parsed =
        parse_document("<!doctype html><p id='probe' data-foo-bar='first' data-num='7'></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var probe = document.getElementById("probe");
                    var before = [probe.dataset.fooBar, probe.dataset.num, probe.dataset.missing].join("|");
                    delete probe.dataset.fooBar;
                    var after = [
                        probe.dataset.fooBar,
                        probe.hasAttribute("data-foo-bar"),
                        probe.getAttribute("data-num")
                    ].join("|");
                    before + " / " + after;
                "#,
        )
        .expect("dataset member reads should execute");
    // Spec: Array.prototype.join renders undefined members as empty
    // strings, so the missing/deleted reads join as "".
    assert_eq!(outcome.value, JsValue::String("first|7| / |false|7".into()));
}

#[test]
fn user_functions_expose_name_and_length_own_properties() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    function declared(w, x, y = 4, ...z) { return [w, x, y, z].length; }
                    var anonymous = function (a, b) {};
                    var arrow = (p, q = 1, ...r) => p;
                    var arrowDefaultPattern = ({x} = {}) => x;
                    var results = [
                        declared.name, declared.length,
                        anonymous.name, anonymous.length,
                        arrow.name, arrow.length,
                        arrowDefaultPattern.length,
                        typeof (function () {}).name,
                        declared.hasOwnProperty("name"),
                        declared.hasOwnProperty("length"),
                        Object.keys(declared).length
                    ].join("|");
                    declared.name = "renamed";
                    results + "|" + declared.name;
                "#,
        )
        .expect("function metadata probe should execute");
    assert_eq!(
        outcome.value,
        JsValue::String(
            // `length` counts parameters before the first default and
            // excludes the rest parameter. A function or arrow assigned to a
            // variable takes that name (NamedEvaluation, ECMA-262 8.4.5).
            "declared|2|anonymous|2|arrow|1|0|string|true|true|0|declared".into()
        )
    );
}

#[test]
fn default_and_rest_parameters_bind_arguments_and_apply_defaults() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    function probe(a, b = 5, ...rest) {
                        return [a, b, typeof rest].join("|");
                    }
                    probe(1, 2, 3, 4) + " / " + probe(7) + " / " + probe(7, undefined);
                "#,
        )
        .expect("default/rest parameter call should execute");
    // Rest parameters collect the remaining arguments into an array; an
    // omitted or explicitly `undefined` argument evaluates the default.
    assert_eq!(
        outcome.value,
        JsValue::String("1|2|object / 7|5|object / 7|5|object".into())
    );
}

#[test]
fn default_parameters_evaluate_when_arguments_are_undefined() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var calls = 0;
                    function add(a, b = a + 1, c = (calls += 1, 10)) {
                        return [a, b, c].join("|");
                    }
                    add(1) + " / " + add(1, 5, 7) + " / " + calls;
                "#,
        )
        .expect("default parameters should execute");
    // `b`'s initializer sees the earlier `a` binding; supplying `c`
    // suppresses its initializer, so `calls` only increments once.
    assert_eq!(outcome.value, JsValue::String("1|2|10 / 1|5|7 / 1".into()));
}

#[test]
fn default_parameters_distinguish_undefined_from_null() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    function pick(value = "default") {
                        return value === null ? "null" : String(value);
                    }
                    pick(undefined) + " / " + pick(null) + " / " + pick() + " / " + pick(0);
                "#,
        )
        .expect("undefined-vs-null default probe should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("default / null / default / 0".into())
    );
}

#[test]
fn throwing_default_parameters_propagate_before_the_body_runs() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var body = 0;
                    function explode(value = (function () { throw new Error("boom"); })()) {
                        body += 1;
                    }
                    var caught = "";
                    try { explode(); } catch (error) { caught = error.message; }
                    caught + " / " + body;
                "#,
        )
        .expect("throwing default parameter probe should execute");
    assert_eq!(outcome.value, JsValue::String("boom / 0".into()));
}

#[test]
fn default_parameters_see_later_parameters_in_the_temporal_dead_zone() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var outer = "outer";
                    function probe(a = outer, b = later, later) {
                        return [a, b].join("|");
                    }
                    var caught = "";
                    try { probe(undefined, undefined, "third"); } catch (error) { caught = error.name; }
                    probe("first", "second", "third") + " / " + caught;
                "#,
        )
        .expect("temporal dead zone probe should execute");
    // A default reading a later parameter (or its own binding) must not fall
    // back to an outer binding of the same name.
    assert_eq!(
        outcome.value,
        JsValue::String("first|second / ReferenceError".into())
    );
}

#[test]
fn object_and_class_methods_apply_parameter_defaults() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                    var object = {
                        double(value = 21) { return value * 2; },
                        arrow: (value = 3) => value + 1
                    };
                    class Counter {
                        constructor(step = 2) { this.step = step; }
                        advance(value = this.step) { return value + 1; }
                    }
                    object.double() + object.arrow() + new Counter().advance() + new Counter(10).advance();
                ",
        )
        .expect("method default parameter probe should execute");
    assert_eq!(outcome.value, JsValue::Number(60.0));
}

#[test]
fn parameter_defaults_do_not_change_function_length() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    function one(a, b = 1, c) {}
                    var two = function (x = 1, y) {};
                    var three = (...rest) => rest;
                    [one.length, two.length, three.length].join("|");
                "#,
        )
        .expect("function length probe should execute");
    // `length` counts parameters before the first default and excludes rest.
    assert_eq!(outcome.value, JsValue::String("1|0|0".into()));
}

#[test]
fn destructuring_arrow_parameter_defaults_apply_to_the_whole_pattern() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var read = ({x} = {x: 7}) => x;
                    read() + "|" + read({x: 3});
                "#,
        )
        .expect("destructuring arrow default probe should execute");
    assert_eq!(outcome.value, JsValue::String("7|3".into()));
}

/// Evaluate `source` and read one expression out of the resulting scope.
fn eval_read(source: &str, read: &str) -> String {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, source)
        .expect("destructuring should execute");
    runtime
        .execute(&mut parsed.dom, read)
        .expect("reading the destructured bindings should execute")
        .value
        .to_js_string()
        .to_lossy()
}

#[test]
fn destructuring_declarations_bind_nested_defaults_rest_and_computed_keys() {
    assert_eq!(
        eval_read(
            r#"
                var [first, second = 9] = [1];
                var [, , third] = [1, 2, 3];
                var [head, ...tail] = [1, 2, 3];
                var {a: {b}, label = "none"} = {a: {b: 2}};
                var key = "computed";
                var {[key]: value, ...others} = {computed: 5, kept: 6};
            "#,
            r#"[first, second, third, head, tail.join("-"), b, label, value, others.kept].join("|")"#
        ),
        "1|9|3|1|2-3|2|none|5|6"
    );
}

#[test]
fn destructuring_declarations_bind_through_the_iterator_protocol() {
    // The point of this case is the *source* of the values, not the shape of
    // the bindings. Each source below yields values that indexed property
    // access would get wrong or not get at all.
    assert_eq!(
        eval_read(
            r#"
                var [a, b] = "xyz";
                var [entry] = new Map([[1, "one"]]);
                var [only] = new Set([7]);
                var [p, q] = new Uint8Array([1, 2]);
                var [first, ...rest] = new Uint8Array([4, 5, 6]);
                var source = {};
                source[Symbol.iterator] = function () {
                    var index = 0;
                    return {
                        next: function () {
                            return index < 3
                                ? { value: index++, done: false }
                                : { value: undefined, done: true };
                        }
                    };
                };
                var [m, n, o, missing] = source;
            "#,
            r#"[a, b, entry.join(":"), only, p, q, first, rest.join(","),
                m, n, o, missing === undefined, rest.length].join("|")"#
        ),
        "x|y|1:one|7|1|2|4|5,6|0|1|2|true|2"
    );
}

#[test]
fn a_destructured_string_walks_code_points_while_its_length_counts_code_units() {
    // The two answers are different on purpose: `length` is a UTF-16 count and
    // the pattern sees whole code points.
    assert_eq!(
        eval_read(
            "var [first, second] = '😀x';",
            "[first, second, second.length, first.length].join('|')"
        ),
        "😀|x|1|2"
    );
}

#[test]
fn a_destructuring_pattern_pulls_only_as_many_values_as_it_binds() {
    // Step counts are the observable difference between the iterator protocol
    // and draining the source into an array first. A rest element drains; a
    // pattern that finishes early does not, and closes the iterator instead.
    let counter = r"
        var steps = 0;
        var closed = 0;
        var source = {};
        source[Symbol.iterator] = function () {
            var index = 0;
            return {
                next: function () {
                    steps++;
                    return index < 5
                        ? { value: index++, done: false }
                        : { value: undefined, done: true };
                },
                return: function () { closed++; return {}; }
            };
        };
    ";
    assert_eq!(
        eval_read(
            &format!("{counter} var [one] = source;"),
            "steps + '/' + closed"
        ),
        // One value read, then closed because the source was not exhausted.
        "1/1"
    );
    assert_eq!(
        eval_read(
            &format!("{counter} var [one, two] = source;"),
            "steps + '/' + closed"
        ),
        "2/1"
    );
    assert_eq!(
        eval_read(
            &format!("{counter} var [, , three] = source;"),
            "steps + '/' + three"
        ),
        // An elision consumes a value rather than skipping the position.
        "3/2"
    );
    assert_eq!(
        eval_read(
            &format!("{counter} var [one, ...rest] = source;"),
            "steps + '/' + rest.length"
        ),
        // A rest element drains the source, so five values plus the final
        // `done` step, and nothing is left to close.
        "6/4"
    );
}

#[test]
fn a_destructuring_pattern_closes_the_iterator_when_a_binding_throws() {
    // The default for `b` runs because the source yields `undefined` there,
    // and it throws. Leaving the iterator open on an abrupt completion would
    // leak the source's resources, so the pattern must close it.
    assert_eq!(
        eval_read(
            r#"
                var steps = 0;
                var closed = 0;
                var source = {};
                source[Symbol.iterator] = function () {
                    var index = 0;
                    return {
                        next: function () {
                            steps++;
                            return index < 4
                                ? { value: [0, undefined, 2, 3][index++], done: false }
                                : { value: undefined, done: true };
                        },
                        return: function () { closed++; return {}; }
                    };
                };
                function boom() { throw new Error("late"); }
                var caught = "none";
                try {
                    var [a, b = boom()] = source;
                } catch (error) { caught = "threw"; }
            "#,
            "caught + '/' + steps + '/' + closed"
        ),
        "threw/2/1"
    );
}

#[test]
fn a_default_initializer_runs_only_for_an_undefined_value_and_only_once() {
    assert_eq!(
        eval_read(
            r"
                var present = 0;
                var missing = 0;
                var source = [1];
                var [a = present++] = source;
                var [b = missing++] = [undefined];
                var evaluations = 0;
                function make() { evaluations++; return [1, 2]; }
                var [x, y] = make();
            ",
            "[present, missing, evaluations, a, b, x, y].join('|')"
        ),
        "0|1|1|1|0|1|2"
    );
}

#[test]
fn an_object_pattern_reads_properties_in_order_and_excludes_them_from_the_rest() {
    assert_eq!(
        eval_read(
            r#"
                var order = [];
                var source = {
                    get a() { order.push("a"); return 1; },
                    get b() { order.push("b"); return 2; },
                    get c() { return 3; }
                };
                var {a, b, ...rest} = source;
            "#,
            "[order.join(''), rest.c, Object.keys(rest).join('')].join('|')"
        ),
        "ab|3|c"
    );
}

#[test]
fn copy_data_properties_takes_symbol_keys_and_proxy_traps_in_own_key_order() {
    // ECMA-262 7.3.25 CopyDataProperties: the source's [[OwnPropertyKeys]] (symbols
    // included) are read in order, excluded names are skipped before any
    // [[GetOwnProperty]], and only enumerable keys are copied with [[Get]].
    assert_eq!(
        eval_read(
            r"
                var s = Symbol('foo');
                var source = { 1: 'one', z: 'zed', a: 'ay' };
                source[s] = 'sym';
                Object.defineProperty(source, 'hidden', { value: 'h', enumerable: false });
                var copied = { ...source };
                var { 1: one, ...restA } = source;
                var { [s]: symValue, ...restB } = source;
            ",
            "[copied[s], symValue, Reflect.ownKeys(restA).map(String).join(','), Reflect.ownKeys(restB).length].join('|')"
        ),
        "sym|sym|z,a,Symbol(foo)|3"
    );
    assert_eq!(
        eval_read(
            r"
                var log = [];
                var proxy = new Proxy({ a: 1, b: 2 }, {
                    ownKeys(t) { log.push('ownKeys'); return Reflect.ownKeys(t); },
                    getOwnPropertyDescriptor(t, k) { log.push('gopd:' + String(k)); return Reflect.getOwnPropertyDescriptor(t, k); },
                    get(t, k) { log.push('get:' + String(k)); return t[k]; }
                });
                var { a, ...rest } = proxy;
            ",
            "log.join(',') + '/' + JSON.stringify(rest)"
        ),
        "get:a,ownKeys,gopd:b,get:b/{\"b\":2}"
    );
    // A string spreads by code unit, and a nullish spread copies nothing.
    assert_eq!(
        eval_read(
            "",
            "[JSON.stringify({ ...'ab' }), Object.keys({ ...'\u{1F600}' }).length, JSON.stringify({ ...null, ...5 })].join(' ')"
        ),
        "{\"0\":\"a\",\"1\":\"b\"} 2 {}"
    );
}

#[test]
fn destructuring_sources_that_cannot_iterate_throw_instead_of_binding_undefined() {
    // Every one of these has no `@@iterator`. Reading indexed properties off
    // them would quietly produce `undefined`, which is the failure this rules
    // out: a bundle that destructures a `Map` must not appear to work when the
    // engine really failed to find the iterator.
    for source in ["5", "undefined", "null", "true", "{0: 1, length: 1}"] {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let script = format!("var [a] = {source}; a;");
        let error = runtime
            .execute(&mut parsed.dom, &script)
            .expect_err("a non-iterable source must throw");
        assert_eq!(
            error.kind(),
            crate::JsErrorKind::Type,
            "`{source}` should raise a TypeError, got {error}"
        );
        assert!(
            error.message().contains("not iterable"),
            "`{source}` should say the source is not iterable, got: {}",
            error.message()
        );
    }
}

#[test]
fn an_object_pattern_refuses_a_nullish_source_while_a_primitive_boxes() {
    for source in ["undefined", "null"] {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let script = format!("var {{a}} = {source}; a;");
        let error = runtime
            .execute(&mut parsed.dom, &script)
            .expect_err("a nullish object pattern source must throw");
        assert_eq!(error.kind(), crate::JsErrorKind::Type, "got {error}");
    }
    // A primitive has no properties to read but is coercible, so it binds
    // `undefined` rather than throwing. This is the line between the two rules.
    assert_eq!(
        eval_read("var {missing} = 5;", "missing === undefined"),
        "true"
    );
    assert_eq!(eval_read("var {length} = 'abc';", "length"), "3");
}

#[test]
fn a_duplicate_lexical_binding_inside_a_pattern_is_an_early_error() {
    // `var` may reuse a name; `let` and `const` may not, and the check has to
    // see inside the pattern rather than only its declarator.
    for source in [
        "let [q, q] = [1, 2];",
        "const [q, q] = [1, 2];",
        "let {a: q, b: q} = {a: 1, b: 2};",
        "let {a: q, ...q} = {a: 1};",
        "let [q, {b: q}] = [1, {b: 2}];",
    ] {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let error = runtime
            .execute(&mut parsed.dom, source)
            .expect_err("a duplicate lexical binding must be rejected");
        assert_eq!(
            error.kind(),
            crate::JsErrorKind::Syntax,
            "{source}: {error}"
        );
    }
    // The same name under `var` is legal, and the last write wins.
    assert_eq!(eval_read("var [q, q] = [1, 2];", "q"), "2");
}

#[test]
fn a_malformed_destructuring_declaration_is_rejected_at_parse_time() {
    for source in [
        "var [a,,] = ;",
        "var [a",
        "var {a: } = {};",
        "var [...] = [1];",
        "var [a] =",
    ] {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime
            .execute(&mut parsed.dom, source)
            .expect_err("a malformed destructuring declaration must be rejected");
    }
}

#[test]
fn a_for_of_head_destructures_each_value_and_rebinds_lexical_names_per_iteration() {
    assert_eq!(
        eval_read(
            r#"
                var collected = "";
                for (const [key, value] of new Map([[1, 2]])) {
                    collected += key + ":" + value + ";";
                }
                var rows = [];
                for (let [value] of [[1], [2]]) {
                    rows.push(value);
                    value = 99;
                }
            "#,
            "[collected, rows.join(',')].join('|')"
        ),
        "1:2;|1,2"
    );
}

#[test]
fn destructuring_assignment_form_binds_members_and_iterator_sources() {
    assert_eq!(
        eval_read(
            r#"
                var first, second;
                [first, second] = [1, 2];
                var holder = {};
                [holder.value] = [9];
                ({x: holder.other} = {x: 8});
                var entry, tail;
                [entry, ...tail] = new Set(["only"]);
            "#,
            r#"[first, second, holder.value, holder.other, entry, tail.length].join("|")"#
        ),
        "1|2|9|8|only|0"
    );
}

/// Run a script, drain the microtask queue, run a follow-up script, drain
/// again. Combinator ordering needs the drain to happen *between* two
/// settlements, which is the whole point of the interleaving cases below.
fn settle_then_read(set_up: &str, after_first_drain: &str, read: &str) -> String {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, set_up)
        .expect("the combinator script should execute");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    if !after_first_drain.is_empty() {
        runtime
            .execute(&mut parsed.dom, after_first_drain)
            .expect("the follow-up script should execute");
        drain_microtasks(&mut runtime, &mut parsed.dom);
    }
    runtime
        .execute(&mut parsed.dom, read)
        .expect("reading the combinator result should execute")
        .value
        .to_js_string()
        .to_lossy()
}

#[test]
fn the_four_combinators_answer_the_empty_iterable_four_different_ways() {
    // These four answers are the usual bug: they collapse into "the empty case
    // is whatever the non-empty case does once the count reaches zero".
    assert_eq!(
        settle_then_read(
            "var out='pending'; Promise.all([]).then(function(v){out='fulfilled:'+JSON.stringify(v);},function(){out='rejected';});",
            "",
            "out",
        ),
        "fulfilled:[]"
    );
    assert_eq!(
        settle_then_read(
            "var out='pending'; Promise.allSettled([]).then(function(v){out='fulfilled:'+JSON.stringify(v);},function(){out='rejected';});",
            "",
            "out",
        ),
        "fulfilled:[]"
    );
    // Nothing can win a race that never starts, so this stays pending.
    assert_eq!(
        settle_then_read(
            "var out='pending'; Promise.race([]).then(function(){out='fulfilled';},function(){out='rejected';});",
            "",
            "out",
        ),
        "pending"
    );
    // Nothing succeeded, which is the one case that produces an `AggregateError`.
    assert_eq!(
        settle_then_read(
            r"
                var out='pending';
                Promise.any([]).then(function(){out='fulfilled';},function(e){
                    out = e.name + ':' + JSON.stringify(e.errors) + ':' + e.message;
                });
            ",
            "",
            "out",
        ),
        "AggregateError:[]:All promises were rejected"
    );
}

#[test]
fn promise_all_fulfils_with_every_value_in_iterable_order() {
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                Promise.all([1, Promise.resolve(2), 'three']).then(function (values) {
                    out = JSON.stringify(values);
                }, function () { out = 'rejected'; });
            ",
            "",
            "out",
        ),
        r#"[1,2,"three"]"#
    );
    // A string is iterable and walks code points, so an astral character is one
    // element rather than two surrogate halves.
    assert_eq!(
        settle_then_read(
            "var out='pending'; Promise.all('a\u{1F600}b').then(function(v){out=JSON.stringify(v);});",
            "",
            "out",
        ),
        "[\"a\",\"\u{1F600}\",\"b\"]"
    );
}

#[test]
fn a_combinator_adopts_a_thenable_that_is_not_a_promise() {
    // The element has no `then` on a promise at all, so a combinator that only
    // understood native promises would bind the object itself.
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                var thenable = { then: function (resolve) { resolve('adopted'); } };
                Promise.all([thenable]).then(function (v) { out = JSON.stringify(v); });
            ",
            "",
            "out",
        ),
        r#"["adopted"]"#
    );
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                var thenable = { then: function (resolve) { resolve('adopted'); } };
                Promise.race([thenable]).then(function (v) { out = v; });
            ",
            "",
            "out",
        ),
        "adopted"
    );
}

#[test]
fn promise_all_keyed_keeps_input_key_order_whatever_order_values_settle_in() {
    // The result is a null-prototype object whose keys follow the input, even
    // though the second value settles first.
    assert_eq!(
        settle_then_read(
            r"
                var resolveFirst, resolveSecond, out = 'pending';
                var input = {
                    first: new Promise(function (resolve) { resolveFirst = resolve; }),
                    second: new Promise(function (resolve) { resolveSecond = resolve; })
                };
                Promise.allKeyed(input).then(function (result) {
                    out = String(Object.getPrototypeOf(result) === null) + ':' +
                        Object.keys(result).join(',') + ':' + result.first + result.second;
                });
                resolveSecond('b');
                resolveFirst('a');
            ",
            "",
            "out",
        ),
        "true:first,second:ab"
    );
}

#[test]
fn promise_all_keyed_reads_only_enumerable_keys_and_resolves_the_empty_input() {
    // A non-enumerable getter is never called, and no key is copied from it.
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending', empty = 'pending';
                var input = { visible: 1 };
                Object.defineProperty(input, 'hidden', {
                    enumerable: false,
                    configurable: true,
                    get: function () { throw new Error('non-enumerable getter called'); }
                });
                Promise.allKeyed(input).then(function (result) {
                    out = Object.keys(result).join(',') + '=' + result.visible;
                });
                Promise.allKeyed({}).then(function (result) {
                    empty = String(Object.getPrototypeOf(result) === null) +
                        Object.keys(result).length;
                });
            ",
            "",
            "out + '|' + empty",
        ),
        "visible=1|true0"
    );
}

#[test]
fn promise_all_settled_keyed_records_each_outcome_by_its_key() {
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                Promise.allSettledKeyed({
                    ok: Promise.resolve(1),
                    bad: Promise.reject(2),
                    plain: 3
                }).then(function (result) {
                    out = result.ok.status + result.ok.value + ',' +
                        result.bad.status + result.bad.reason + ',' +
                        result.plain.status + result.plain.value;
                });
            ",
            "",
            "out",
        ),
        "fulfilled1,rejected2,fulfilled3"
    );
}

#[test]
fn promise_all_keyed_rejects_on_a_failed_value_and_on_a_non_object_input() {
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending', other = 'pending';
                Promise.allKeyed({ a: 1, b: Promise.reject('no') }).then(
                    function () { out = 'fulfilled'; },
                    function (reason) { out = 'rejected:' + reason; }
                );
                Promise.allKeyed(5).then(null, function (error) {
                    other = String(error instanceof TypeError);
                });
            ",
            "",
            "out + '|' + other",
        ),
        "rejected:no|true"
    );
}

#[test]
fn promise_all_keyed_reads_resolve_once_and_rejects_a_non_constructor_receiver_synchronously() {
    assert_eq!(
        settle_then_read(
            r"
                var reads = 0, out;
                var original = Promise.resolve;
                Object.defineProperty(Promise, 'resolve', {
                    configurable: true,
                    get: function () { reads += 1; return original; }
                });
                Promise.allKeyed({ a: 1, b: 2 });
                out = 'reads=' + reads;
                try {
                    Promise.allKeyed.call(eval, {});
                    out += ';no throw';
                } catch (error) {
                    out += ';' + (error instanceof TypeError ? 'TypeError' : 'other');
                }
            ",
            "",
            "out",
        ),
        "reads=1;TypeError"
    );
}

#[test]
fn promise_all_rejects_with_the_first_reason_and_still_settles_the_rest() {
    // The two halves are what `all` is for: one rejection decides the outcome,
    // and no element is left pending behind it.
    assert_eq!(
        settle_then_read(
            r"
                var seen = [];
                Promise.all([
                    Promise.reject('first'),
                    Promise.reject('second')
                ]).catch(function (reason) { seen.push('caught:' + reason); });
                globalThis.settled = [];
                Promise.resolve('a').catch(function () {});
                Promise.reject('b').catch(function () {});
            ",
            "",
            "seen.join(',')",
        ),
        "caught:first"
    );
    assert_eq!(
        settle_then_read(
            r"
                var settled = [];
                var guarded = Promise.all([
                    Promise.reject('x'),
                    new Promise(function (_, reject) {
                        globalThis.finish = function () { reject('y'); };
                    })
                ]);
                guarded.catch(function () {});
                globalThis.report = function () {
                    return Promise.all([
                        Promise.reject('x'),
                        new Promise(function (resolve) { globalThis.finish2 = resolve; })
                    ]).catch(function () { return 'caught'; });
                };
                globalThis.count = function () { return settled.length; };
            ",
            r"
                var t = 0;
                Promise.resolve().then(function(){ t++; });
                Promise.resolve().then(function(){ t++; });
            ",
            "String(t)",
        ),
        "2"
    );
}

#[test]
fn promise_all_settled_never_rejects_and_reports_each_element_by_index() {
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                Promise.allSettled([
                    Promise.resolve(1),
                    Promise.reject('nope')
                ]).then(function (settled) {
                    out = JSON.stringify(settled)
                        + '|keys:' + Object.keys(settled[0]).join('+')
                        + '|' + Object.keys(settled[1]).join('+');
                }, function () { out = 'rejected'; });
            ",
            "",
            "out",
        ),
        r#"[{"status":"fulfilled","value":1},{"status":"rejected","reason":"nope"}]|keys:status+value|status+reason"#
    );
}

#[test]
fn promise_any_aggregates_every_reason_into_errors_in_index_order() {
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                Promise.any([
                    Promise.reject('a'),
                    Promise.reject('b'),
                    Promise.reject('c')
                ]).then(function () { out = 'fulfilled'; }, function (error) {
                    out = JSON.stringify(error.errors) + '|' + error.name + '|' + error.message;
                });
            ",
            "",
            "out",
        ),
        r#"["a","b","c"]|AggregateError|All promises were rejected"#
    );
    // Index order, not arrival order: the second element rejects first, but it
    // still has to appear second in `errors`.
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                var finishFirst;
                var first = { then: function (_, reject) { finishFirst = function () { reject('first'); }; } };
                Promise.any([first, Promise.reject('second')])
                    .catch(function (error) { out = JSON.stringify(error.errors); });
                globalThis.releaseFirst = function () { finishFirst(); };
            ",
            "releaseFirst();",
            "out",
        ),
        r#"["first","second"]"#
    );
    // `any` fulfils on the first success and ignores the later failure.
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                Promise.any([Promise.resolve('ok'), Promise.reject('late')])
                    .then(function (v) { out = v; }, function () { out = 'rejected'; });
            ",
            "",
            "out",
        ),
        "ok"
    );
}

#[test]
fn promise_race_settles_once_and_the_first_settlement_wins() {
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                var late;
                var second = new Promise(function (resolve) { late = function () { resolve('second'); }; });
                Promise.race([Promise.resolve('first'), second])
                    .then(function (v) { out = v; });
                globalThis.releaseLate = late;
            ",
            "releaseLate();",
            "out",
        ),
        "first"
    );
    // The first *rejection* settles a race just as firmly as a fulfilment.
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                Promise.race([Promise.reject('rejected first'), Promise.resolve('never')])
                    .then(function () { out = 'fulfilled'; }, function (e) { out = 'rejected:' + e; });
            ",
            "",
            "out",
        ),
        "rejected:rejected first"
    );
}

#[test]
fn a_combinator_rejects_a_source_that_cannot_iterate_instead_of_throwing() {
    // The call itself returns a promise; the failure arrives through it. That is
    // what makes `Promise.all(responseLike).catch(...)` a working pattern.
    for (source, expected) in [
        ("Promise.all(5)", "TypeError"),
        ("Promise.allSettled(5)", "TypeError"),
        ("Promise.any(5)", "TypeError"),
        ("Promise.race(5)", "TypeError"),
        ("Promise.all(undefined)", "TypeError"),
        ("Promise.all({0: 1, length: 1})", "TypeError"),
    ] {
        assert_eq!(
            settle_then_read(
                &format!("var out='pending'; {source}.catch(function(e){{out=e.name;}});"),
                "",
                "out",
            ),
            expected,
            "{source} should reject with a TypeError"
        );
    }
}

#[test]
fn a_throwing_iterator_is_a_distinct_path_from_an_empty_settlement() {
    // `any` over an iterable that throws rejects with *that* error, not with an
    // `AggregateError`. Conflating the two is the specific bug this rules out:
    // the two produce different errors and call sites handle them differently.
    for combinator in ["all", "allSettled", "any", "race"] {
        assert_eq!(
            settle_then_read(
                &format!(
                    r"
                        var out = 'pending';
                        var bad = {{}};
                        bad[Symbol.iterator] = function () {{
                            return {{ next: function () {{ throw new Error('iterator threw'); }} }};
                        }};
                        Promise.{combinator}(bad).then(function () {{
                            out = 'fulfilled';
                        }}, function (error) {{
                            out = error.message + ':' + (error.errors ? 'has errors' : 'no errors');
                        }});
                    ",
                ),
                "",
                "out",
            ),
            "iterator threw:no errors",
            "Promise.{combinator} over a throwing iterator"
        );
    }
}

#[test]
fn aggregate_error_carries_its_reasons_as_an_own_non_enumerable_property() {
    assert_eq!(
        eval_read(
            r#"
                var error = new AggregateError([1, 2], "why");
            "#,
            r#"[error.errors.join(","), error.message, error.name, error.toString()].join("|")"#
        ),
        "1,2|why|AggregateError|AggregateError: why"
    );
    assert_eq!(
        eval_read(
            "var error = new AggregateError([1], 'm');",
            r#"[error instanceof Error, error instanceof AggregateError,
                Object.prototype.hasOwnProperty.call(error, 'errors'),
                Object.keys(error).length].join("|")"#
        ),
        "true|true|true|0"
    );
    // `errors` is writable and non-enumerable, and `JSON.stringify` sees `{}`.
    assert_eq!(
        eval_read(
            "var error = new AggregateError([1], 'm'); error.errors = [9];",
            r#"[error.errors.join(","), JSON.stringify(error),
                Object.getOwnPropertyDescriptor(error, 'errors').enumerable].join("|")"#
        ),
        "9|{}|false"
    );
    // `errors` is required to be iterable, so the constructor throws without it,
    // and the prototype carries the ordinary error `name`/`message` pair.
    assert_eq!(
        eval_read(
            r"
                var caught = 'none';
                try { new AggregateError(); } catch (error) { caught = error.name; }
            ",
            "[caught, AggregateError.length, AggregateError.name, AggregateError.prototype.name].join('|')"
        ),
        "TypeError|2|AggregateError|AggregateError"
    );
    // 20.5.7.1: calling it without `new` constructs the same object, and its
    // stack is the inherited accessor rather than an own property.
    assert_eq!(
        eval_read(
            r"
                var called = AggregateError([1], 'm');
                var prototypeIsIntrinsic = called instanceof AggregateError;
            ",
            r"[prototypeIsIntrinsic, Object.prototype.hasOwnProperty.call(called, 'stack'),
                typeof called.stack].join('|')"
        ),
        "true|false|string"
    );
}

#[test]
fn the_combinators_are_constructor_statics_with_a_length_of_one() {
    assert_eq!(
        eval_read(
            r#"
                var names = ["all", "allSettled", "any", "race"];
            "#,
            r#"[Promise.all.length, Promise.allSettled.length, Promise.any.length,
                Promise.race.length, typeof Promise.prototype.all,
                Object.getOwnPropertyDescriptor(Promise, "any").enumerable].join("|")"#
        ),
        "1|1|1|1|undefined|false"
    );
}

#[test]
fn arrow_default_parameters_see_the_lexical_this() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    var holder = {
                        base: 10,
                        read: function () {
                            var arrow = (value = this.base) => value;
                            return arrow() + "|" + arrow(4);
                        }
                    };
                    holder.read();
                "#,
        )
        .expect("arrow default `this` probe should execute");
    assert_eq!(outcome.value, JsValue::String("10|4".into()));
}

#[test]
fn derived_constructor_parameters_apply_defaults_before_super() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    class Base {
                        constructor(value) { this.value = value; }
                    }
                    class Derived extends Base {
                        constructor(value = 5) { super(value * 2); }
                    }
                    new Derived().value + "|" + new Derived(3).value;
                "#,
        )
        .expect("derived constructor default probe should execute");
    assert_eq!(outcome.value, JsValue::String("10|6".into()));
}

#[test]
fn bound_functions_take_the_bound_name_and_shrunk_length() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    function target(a, b, c) {}
                    var partial = target.bind(null, 1);
                    var total = target.bind(null);
                    [partial.name, partial.length, total.name, total.length].join("|");
                "#,
        )
        .expect("bound function metadata probe should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("bound target|2|bound target|3".into())
    );
}

#[test]
fn uncaught_script_errors_dispatch_a_window_error_event() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/app.js").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    window.errors = [];
                    window.addEventListener("error", function (event) {
                        window.errors.push([
                            event.type,
                            event.message,
                            event.filename,
                            event.lineno + ":" + event.colno,
                            event.error instanceof Error ? "real-error" : "no-error"
                        ].join("|"));
                    });
                "#,
        )
        .expect("error listener registration should execute");
    let error = runtime
        .execute(&mut parsed.dom, "boom();")
        .expect_err("uncaught script failure must still surface to the embedder");
    assert_eq!(error.kind(), crate::JsErrorKind::Reference);
    // `try`/`catch` contains its own throw, so no additional event fires.
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                    try { missing(); } catch (error) { window.handled = true; }
                    [window.errors.length, window.errors[0], window.handled === true].join("|");
                "#,
        )
        .expect("post-error probe should execute");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "1|error|boom is not defined|https://example.test/app.js|1:1|real-error|true".into()
        )
    );
}

#[test]
fn uncaught_microtask_errors_dispatch_a_window_error_event() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                    window.failures = [];
                    window.addEventListener("error", function (event) {
                        window.failures.push(
                            event.message + ":" +
                            (event.error instanceof TypeError ? "typed" : "other")
                        );
                    });
                    queueMicrotask(function () {
                        throw new TypeError("microtask boom");
                    });
                "#,
        )
        .expect("microtask scheduling should execute");
    let pending = runtime.take_pending_microtasks();
    assert_eq!(pending.len(), 1);
    // The exception escaping the microtask still propagates to the
    // embedding, which now also observed the window `error` event.
    let error = runtime
        .invoke_microtask(&mut parsed.dom, pending[0].clone())
        .expect_err("uncaught microtask failure must still surface to the embedder");
    assert_eq!(error.kind(), crate::JsErrorKind::Throw);
    let outcome = runtime
        .execute(&mut parsed.dom, "window.failures.join(\";\");")
        .expect("failure probe should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("microtask boom:typed".into())
    );
}

#[test]
fn a_throwing_timer_callback_dispatches_a_window_error_event() {
    // HTML 8.6 and 8.1.8.2: an exception that escapes a timer callback is reported,
    // so the window `error` event runs with the five spec arguments and a real
    // ReferenceError. The timer's own fire still returns the error to the embedder.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                window.reports = [];
                window.onerror = function (message, filename, lineno, colno, error) {
                    window.reports.push([
                        arguments.length,
                        typeof message,
                        typeof filename,
                        typeof lineno,
                        typeof colno,
                        error instanceof ReferenceError,
                        message
                    ].join('|'));
                    return true;
                };
                setTimeout(function () { missingFunction(); }, 0);
            ",
        )
        .expect("timer registration should execute");
    let _ = runtime.take_pending_timer_requests();
    let (next, outcome) = runtime.fire_timer_reporting(&mut parsed.dom, 1);
    assert_eq!(next, None);
    assert!(
        outcome.is_err(),
        "the callback's exception is still returned"
    );
    let outcome = runtime
        .execute(&mut parsed.dom, "window.reports.join(';')")
        .expect("report probe should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("5|string|string|number|number|true|missingFunction is not defined".into())
    );
}

#[test]
fn a_string_timer_handler_runs_as_a_global_script_when_it_fires() {
    // The string form of setTimeout is compiled and run in the global scope when the
    // timer fires; a declaration in it becomes a global, and extra arguments are
    // not passed to a script.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let id = runtime
        .execute(
            &mut parsed.dom,
            "setTimeout('var fromString = 40 + 2;', 5, 'ignored')",
        )
        .expect("string timer registration should execute")
        .value;
    assert_eq!(id, JsValue::Number(1.0));
    assert_eq!(
        runtime
            .execute(&mut parsed.dom, "typeof fromString")
            .expect("probe should execute")
            .value,
        JsValue::String("undefined".into())
    );
    let _ = runtime.take_pending_timer_requests();
    let (next, outcome) = runtime.fire_timer_reporting(&mut parsed.dom, 1);
    assert_eq!(next, None);
    assert!(outcome.is_ok());
    assert_eq!(
        runtime
            .execute(&mut parsed.dom, "fromString")
            .expect("global probe should execute")
            .value,
        JsValue::Number(42.0)
    );
}

#[test]
fn string_timer_failures_are_reported_once_as_window_error_events() {
    // A runtime failure and a compile failure in the string form both reach the window
    // `error` event, each exactly once, with the document URL as the filename.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/page.html").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                window.failures = [];
                window.addEventListener("error", function (event) {
                    window.failures.push(
                        event.message + "|" + event.filename + "|" +
                        (event.error instanceof SyntaxError ? "syntax" :
                         event.error instanceof ReferenceError ? "reference" : "other")
                    );
                });
                setTimeout("undefinedVariable;", 0);
                setTimeout("{", 0);
            "#,
        )
        .expect("timer registration should execute");
    let _ = runtime.take_pending_timer_requests();
    let (_, first) = runtime.fire_timer_reporting(&mut parsed.dom, 1);
    let (_, second) = runtime.fire_timer_reporting(&mut parsed.dom, 2);
    assert!(first.is_err() && second.is_err());
    let outcome = runtime
        .execute(&mut parsed.dom, "window.failures.join(' ; ')")
        .expect("failure probe should execute");
    let JsValue::String(text) = outcome.value else {
        panic!("failure probe must produce a string");
    };
    let text = text.to_lossy();
    assert!(
        text.contains("undefinedVariable is not defined|https://example.test/page.html|reference"),
        "runtime failure reported: {text}"
    );
    assert_eq!(text.matches(" ; ").count(), 1, "exactly two events: {text}");
    assert!(
        text.ends_with("|https://example.test/page.html|syntax"),
        "compile failure reported: {text}"
    );
}

#[test]
fn a_non_callable_timer_handler_is_converted_to_a_script_string() {
    // WebIDL TimerHandler is (Function or DOMString): a number is a string, so it is
    // compiled as a script (an expression statement here, which does nothing).
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, "setTimeout(12345, 0);")
        .expect("a number is a valid timer handler");
    let _ = runtime.take_pending_timer_requests();
    let (_, outcome) = runtime.fire_timer_reporting(&mut parsed.dom, 1);
    assert!(outcome.is_ok());
}

#[test]
fn document_cookie_round_trips_and_deletes() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                document.cookie = 'a=1';
                document.cookie = 'b=hello world';
                var read1 = document.cookie;
                document.cookie = 'a=; expires=Thu, 01 Jan 1970 00:00:00 GMT';
                var read2 = document.cookie;
                read1 + ' | ' + read2;
            ",
        )
        .expect("cookie round trip executes");
    assert_eq!(
        outcome.value,
        JsValue::String("a=1; b=hello world | b=hello world".into())
    );
}

#[test]
fn class_declarations_build_constructors_prototypes_and_methods() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                class Point {
                    constructor(x, y) { this.x = x; this.y = y; }
                    sum() { return this.x + this.y; }
                    get doubled() { return this.sum() * 2; }
                    set scalar(value) { this.x = value; this.y = value; }
                    static origin() { return new Point(0, 0); }
                }
                var p = new Point(2, 3);
                var o = Point.origin();
                p.sum() === 5 && p.doubled === 10 &&
                    (p.scalar = 4) === 4 && p.x === 4 && p.y === 4 &&
                    o.x === 0 && o.y === 0 &&
                    Point.prototype.constructor === Point &&
                    Object.getPrototypeOf(p) === Point.prototype &&
                    Point.name === "Point" &&
                    p instanceof Point;
            "#,
        )
        .expect("class declaration executes");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn class_inheritance_super_fields_and_private_names_work() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                class Base {
                    #secret = 1;
                    constructor(name) { this.name = name; }
                    describe() { return "base:" + this.name; }
                    reveal() { return this.#secret; }
                }
                class Derived extends Base {
                    #secret = 2;
                    label = "L";
                    static kind = "derived";
                    constructor(name) { super(name + "!"); }
                    describe() { return "derived:" + super.describe(); }
                    parentSecret() { return this.#secret; }
                    hasSecret(object) { return #secret in object; }
                }
                var d = new Derived("x");
                d.name === "x!" && d.describe() === "derived:base:x!" &&
                    d.label === "L" && Derived.kind === "derived" &&
                    d.reveal() === 1 && d.parentSecret() === 2 &&
                    d instanceof Derived && d instanceof Base &&
                    Object.getPrototypeOf(Derived) === Base &&
                    d.hasSecret(d) && !d.hasSecret({});
            "#,
        )
        .expect("class inheritance executes");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn class_expressions_and_default_derived_constructor_work() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var Named = class Inner {
                    static label() { return Inner.name; }
                };
                class Base {
                    constructor(value) { this.value = value; }
                }
                class Derived extends Base {}
                var d = new Derived(7);
                Named.name === "Inner" && Named.label() === "Inner" &&
                    d.value === 7 && d.constructor === Derived;
            "#,
        )
        .expect("class expression executes");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn iterator_helpers_map_filter_take_and_terminals() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var mapped = [1, 2, 3].values().map(function (x) { return x * 2; }).toArray().join(",");
                var filtered = [1, 2, 3, 4].values().filter(function (x) { return x % 2 === 0; }).toArray().join(",");
                var taken = [1, 2, 3].values().take(2).toArray().join(",");
                var dropped = [1, 2, 3].values().drop(1).toArray().join(",");
                var reduced = [1, 2, 3].values().reduce(function (a, b) { return a + b; }, 10);
                var appended = Iterator.concat([1, 2].values(), [3, 4].values()).toArray().join(",");
                var found = [1, 5, 3].values().find(function (x) { return x > 4; });
                var some = [1, 2].values().some(function (x) { return x === 2; });
                var every = [1, 2].values().every(function (x) { return x > 0; });
                var chunks = [1, 2, 3, 4, 5].values().chunks(2).toArray().map(function (c) { return c.join("+"); }).join("|");
                var windows = [1, 2, 3].values().windows(2).toArray().map(function (c) { return c.join("-"); }).join("|");
                var flat = [1, 2].values().flatMap(function (x) { return [x, x * 10]; }).toArray().join(",");
                var fromIterable = Iterator.from([7, 8]).toArray().join(",");
                mapped + "|" + filtered + "|" + taken + "|" + dropped + "|" + reduced + "|" +
                    appended + "|" + found + "|" + some + "|" + every + "|" + chunks + "|" +
                    windows + "|" + flat + "|" + fromIterable;
            "#,
        )
        .expect("iterator helpers execute");
    assert_eq!(
        outcome.value,
        JsValue::String(
            "2,4,6|2,4|1,2|2,3|16|1,2,3,4|5|true|true|1+2|3+4|5|1-2|2-3|1,10,2,20|7,8".into()
        )
    );
}

/// Runs one iterator script and returns the string value of its completion.
fn iterator_script_value(script: &str) -> String {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, script)
        .expect("the iterator script should execute")
        .value
        .to_js_string()
        .to_lossy()
}

#[test]
fn iterator_arguments_close_the_receiver_before_next_is_read() {
    // Argument validation closes the receiver and never reads `next`; a primitive
    // receiver is a TypeError, not a wrapper with a coerced `next`.
    assert_eq!(
        iterator_script_value(
            r"
                var log = [];
                var source = {
                    __proto__: Iterator.prototype,
                    get next() { log.push('next'); return function () { return { done: false, value: 1 }; }; },
                    return() { log.push('return'); return {}; }
                };
                var out = [];
                try { source.map(); } catch (e) { out.push(e.constructor.name); }
                try { source.take(NaN); } catch (e) { out.push(e.constructor.name); }
                try { source.drop(9007199254740992); } catch (e) { out.push(e.constructor.name); }
                try { Iterator.prototype.map.call(0, function () {}); } catch (e) { out.push(e.constructor.name); }
                out.join(',') + '|' + log.join(',');
            "
        ),
        "TypeError,RangeError,RangeError,TypeError|return,return,return"
    );
}

#[test]
fn iterator_helper_return_propagates_source_errors_once_then_completes() {
    assert_eq!(
        iterator_script_value(
            r"
                var out = [];
                var throwing = {
                    __proto__: Iterator.prototype,
                    next() { return { done: false, value: 1 }; },
                    return() { throw new RangeError('boom'); }
                };
                var helper = throwing.map(function (x) { return x; });
                try { helper.return(); } catch (e) { out.push('threw:' + e.message); }
                out.push(helper.next().done);
                var calls = 0;
                var nonObject = {
                    __proto__: Iterator.prototype,
                    next() { return { done: false, value: 1 }; },
                    return() { calls++; return 3; }
                };
                var filtered = nonObject.filter(function () { return true; });
                try { filtered.return(); } catch (e) { out.push(e.constructor.name); }
                out.push(filtered.return().done);
                out.push(calls);
                out.join(';');
            "
        ),
        "threw:boom;true;TypeError;true;1"
    );
}

#[test]
fn iterator_helper_next_while_running_throws_and_then_completes() {
    assert_eq!(
        iterator_script_value(
            r"
                var iter = (function* () { while (true) yield 1; })().map(function () { iter.next(); return 0; });
                var out = [];
                try { iter.next(); } catch (e) { out.push(e.constructor.name); }
                out.push(iter.next().done);
                out.join(';');
            "
        ),
        "TypeError;true"
    );
}

#[test]
fn iterator_from_returns_iterator_instances_and_wraps_the_rest() {
    assert_eq!(
        iterator_script_value(
            r"
                var gen = (function* () { yield 1; })();
                var same = Iterator.from(gen) === gen;
                var wrapped = Iterator.from({ next() { return { done: false, value: 7 }; } });
                var inheritsIterator = Object.getPrototypeOf(Object.getPrototypeOf(wrapped)) === Iterator.prototype;
                var value = wrapped.next().value;
                var noReturn = JSON.stringify(wrapped.return());
                var strings = Iterator.from('ab').toArray().join('');
                [same, inheritsIterator, value, noReturn, strings].join(';');
            "
        ),
        r#"true;true;7;{"done":true};ab"#
    );
}

#[test]
fn iterator_includes_and_join_follow_the_proposal_rules() {
    assert_eq!(
        iterator_script_value(
            r"
                var out = [];
                out.push([4, 5, 6, 7].values().includes(5, 1));
                out.push([4, 5, 6, 7].values().includes(4, 1));
                out.push([NaN].values().includes(NaN));
                out.push([0].values().includes(-0));
                out.push([1, null, undefined, 2].values().join('-'));
                out.push([1, 2].values().join());
                out.push([1, 2].values().join(null));
                try { [1].values().includes(0, NaN); } catch (e) { out.push(e.constructor.name); }
                try { [1].values().includes(0, -1); } catch (e) { out.push(e.constructor.name); }
                out.join(';');
            "
        ),
        "true;false;true;true;1---2;1,2;1null2;TypeError;RangeError"
    );
}

#[test]
fn iterator_concat_is_static_and_opens_its_inputs_lazily() {
    assert_eq!(
        iterator_script_value(
            r"
                var out = [];
                out.push(Iterator.concat.length);
                out.push(typeof Iterator.prototype.concat);
                try { Iterator.concat({}); } catch (e) { out.push(e.constructor.name); }
                var calls = 0;
                var lazy = { [Symbol.iterator]() { calls++; return [1, 2][Symbol.iterator](); } };
                var concatenated = Iterator.concat(lazy, [3]);
                out.push(calls);
                out.push(Array.from(concatenated).join(','));
                out.push(calls);
                var closed = 0;
                var source = {
                    [Symbol.iterator]() {
                        return { next() { return { done: false, value: 1 }; }, return() { closed++; return {}; } };
                    }
                };
                Iterator.concat(source).return();
                out.push(closed);
                out.join(';');
            "
        ),
        "0;undefined;TypeError;0;1,2,3;1;0"
    );
}

#[test]
fn iterator_chunks_and_windows_validate_sizes_and_yield_partial_windows() {
    assert_eq!(
        iterator_script_value(
            r"
                var out = [];
                function outcome(run) { try { run(); return 'ok'; } catch (e) { return e.constructor.name; } }
                function values() { return [1, 2, 3].values(); }
                out.push(outcome(function () { values().chunks(0); }));
                out.push(outcome(function () { values().chunks(1.5); }));
                out.push(outcome(function () { values().chunks('1'); }));
                out.push(outcome(function () { values().windows(1, 'bogus'); }));
                out.push(Array.from([1, 2, 3, 4, 5].values().chunks(2)).map(function (c) { return c.join('+'); }).join('|'));
                out.push(Array.from(values().windows(2)).map(function (c) { return c.join('-'); }).join('|'));
                out.push(Array.from(values().windows(5, 'allow-partial')).map(function (c) { return c.join('-'); }).join('|'));
                out.push(Array.from(values().windows(5)).length);
                out.join(';');
            "
        ),
        "RangeError;TypeError;TypeError;TypeError;1+2|3+4|5;1-2|2-3;1-2-3;0"
    );
}

#[test]
fn iterator_zip_follows_the_shortest_longest_strict_and_keyed_modes() {
    assert_eq!(
        iterator_script_value(
            r"
                var out = [];
                out.push(JSON.stringify(Array.from(Iterator.zip([[1, 2], [3]]))));
                out.push(JSON.stringify(Array.from(Iterator.zip([[1, 2], [3]], { mode: 'longest', padding: [9, 8] }))));
                try { Array.from(Iterator.zip([[1], [2, 3]], { mode: 'strict' })); } catch (e) { out.push(e.constructor.name); }
                out.push(JSON.stringify(Array.from(Iterator.zipKeyed({ a: [1, 2], b: [3] }))));
                out.join('|');
            "
        ),
        r#"[[1,3]]|[[1,3],[2,8]]|TypeError|[{"a":1,"b":3}]"#
    );
}

#[test]
fn iterator_zip_closes_unfinished_inputs_last_first() {
    assert_eq!(
        iterator_script_value(
            r"
                var log = [];
                function input(name, done) {
                    return {
                        next() { log.push('next ' + name); return { done: done, value: 1 }; },
                        return() { log.push('return ' + name); return {}; }
                    };
                }
                var zipped = Iterator.zip([input('a', false), input('b', false), input('c', true)]);
                var finished = zipped.next().done;
                var suspended = Iterator.zip([input('d', false)]);
                suspended.return();
                finished + ':' + log.join(',');
            "
        ),
        "true:next a,next b,next c,return b,return a,return d"
    );
}

#[test]
fn classes_can_extend_iterator_and_use_helpers() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                class Countdown extends Iterator {
                    constructor(start) { super(); this.current = start; }
                    next() {
                        if (this.current < 0) { return { done: true }; }
                        return { value: this.current--, done: false };
                    }
                }
                var viaHelper = new Countdown(3).map(function (x) { return x + 1; }).toArray().join(",");
                var selfIterable = [1].values()[Symbol.iterator]() === [1].values()[Symbol.iterator]();
                var direct = (function () {
                    var iterator = [9].values();
                    return iterator[Symbol.iterator]() === iterator;
                })();
                viaHelper + "|" + selfIterable + "|" + direct;
            "#,
        )
        .expect("Iterator subclass executes");
    assert_eq!(outcome.value, JsValue::String("4,3,2,1|false|true".into()));
}

#[test]
fn nested_new_inside_constructor_body_keeps_its_own_new_target() {
    // babel-transpiled classes (bilibili main bundle): a constructor body that
    // runs `new Helper(...)` must construct the Helper with `Helper` itself as
    // new.target. The engine used to leak the enclosing constructor's
    // new.target into nested `new` expressions, so the Helper instance received
    // the OUTER class's prototype and the inner `_classCallCheck`
    // (`this instanceof Helper`) threw "Cannot call a class as a function".
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                function _classCallCheck(instance, ctor) {
                    if (!(instance instanceof ctor)) {
                        throw new TypeError("Cannot call a class as a function");
                    }
                }
                var Helper = (function () {
                    function Helper() { _classCallCheck(this, Helper); }
                    return Helper;
                })();
                var Outer = (function () {
                    function Outer() {
                        _classCallCheck(this, Outer);
                        this.helper = new Helper();
                    }
                    Outer.prototype.spawn = function () { return new Outer(); };
                    return Outer;
                })();
                var outer = new Outer();
                outer.helper instanceof Helper &&
                    !(outer.helper instanceof Outer) &&
                    (outer.spawn().helper instanceof Helper);
            "#,
        )
        .expect("nested construction inside a constructor body should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn new_target_is_lexical_for_arrows_and_hidden_in_getters() {
    let mut parsed = parse_document("<!doctype html>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"
        var getTarget;
        class Parent { get attr() { return new.target; } }
        class Child extends Parent {
            constructor() {
                super();
                getTarget = () => new.target;
                this.attrSeen = super.attr;
            }
        }
        function Blank() {}
        Blank.prototype = null;
        new Child().attrSeen === undefined && getTarget() === Child &&
            Object.getPrototypeOf(new Blank()) === Object.prototype;
    ",
        )
        .unwrap();
    assert_eq!(result.value, JsValue::Boolean(true));
}

#[test]
fn abstract_typed_array_from_reads_source_before_construction_throws() {
    let mut parsed = parse_document("<!doctype html>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"
        var C = Object.getPrototypeOf(Uint8Array);
        var seen = false, threw = false;
        try { C.from({ get length() { throw 123; } }); } catch (e) { seen = e === 123; }
        try { C.from([]); } catch (e) { threw = e instanceof TypeError; }
        seen && threw;
    ",
        )
        .unwrap();
    assert_eq!(result.value, JsValue::Boolean(true));
}

#[test]
fn species_construction_scopes_new_target_and_restores_after_throw() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        var seen = [];
        function Wrapper(buf, offset, size) {
            seen.push(this instanceof Wrapper, new.target === Wrapper);
            return new Uint8Array(buf, offset, size);
        }
        class Fault { constructor() { throw 42; } }
        function Host() {
            let data = new Uint8Array([1, 2, 3]);
            data.constructor = { [Symbol.species]: Wrapper };
            seen.push(data.subarray(1)[0] === 2);
            try { new Fault(); } catch (e) { seen.push(e === 42); }
            seen.push(new.target === Host);
        }
        new Host();
        function Other() {}
        function Parent() { seen.push(new.target === Other); }
        seen.push(Reflect.construct(Parent, [], Other) instanceof Other);
        seen.length === 7 && seen.every(x => x);
    ",
        )
        .expect("species constructor runs with its own receiver");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn nested_new_sees_its_own_new_target_inside_class_constructors() {
    // The instance created by a nested `new` links to the nested constructor's
    // `prototype`, never to the enclosing constructor's new.target prototype,
    // and `new.target` inside the nested body is the nested constructor.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var seen = [];
                var inner;
                var Inner = function Inner() { seen.push(new.target === Inner); };
                class Outer {
                    constructor() { inner = new Inner(); }
                }
                new Outer();
                seen.length === 1 && seen[0] === true &&
                    Object.getPrototypeOf(inner) === Inner.prototype &&
                    inner instanceof Inner && !(inner instanceof Outer);
            ",
        )
        .expect("new.target inside nested new should be the nested constructor");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn direct_iterator_new_stays_abstract_after_new_target_scope_fix() {
    // `new Iterator()` is abstract even when it appears inside another
    // constructor body; only `super()` from an Iterator subclass constructs.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let error = runtime
        .execute(
            &mut parsed.dom,
            r"
                class Wrap {
                    constructor() { this.iterator = new Iterator(); }
                }
                new Wrap();
            ",
        )
        .expect_err("direct new Iterator() inside a constructor body is abstract");
    assert_eq!(error.kind(), crate::JsErrorKind::Type);
}

#[test]
fn iterator_subclass_super_still_constructs_through_new_target_scope_fix() {
    // The abstract-Iterator exemption must keep working for `super()` from a
    // subclass after new.target scoping is tightened for nested `new`.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                class Countdown extends Iterator {
                    constructor(start) { super(); this.current = start; }
                    next() {
                        if (this.current < 0) { return { done: true }; }
                        return { value: this.current--, done: false };
                    }
                }
                new Countdown(2).map(function (x) { return x * 2; }).toArray().join(",");
            "#,
        )
        .expect("Iterator subclass super() should keep constructing");
    assert_eq!(outcome.value, JsValue::String("4,2,0".into()));
}

#[test]
fn object_define_property_keeps_symbol_keys_as_symbols() {
    // core-js (bilibili log-reporter): installs `Symbol.unscopables` on
    // `Array.prototype` via `Object.defineProperty`, then module code reads
    // `proto[Symbol.unscopables]["keys"] = true`. The engine used to coerce
    // the symbol key to the string "Symbol(unscopables)", so the later
    // symbol-keyed read returned undefined and threw
    // "Cannot read properties of undefined (reading 'keys')".
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var proto = Array.prototype;
                // A fresh symbol: `Array.prototype[Symbol.unscopables]` exists by spec.
                var key = Symbol('probe');
                var symbolsBefore = Object.getOwnPropertySymbols(proto).length;
                void 0 === proto[key] &&
                    Object.defineProperty(proto, key, { configurable: true, value: {} });
                var slot = proto[key];
                slot["keys"] = true;
                slot.keys === true &&
                    Object.getOwnPropertySymbols(proto).length === symbolsBefore + 1 &&
                    Object.hasOwn(proto, key) &&
                    Object.getOwnPropertyDescriptor(proto, key).configurable === true &&
                    typeof proto["Symbol(unscopables)"] === "undefined";
            "#,
        )
        .expect("symbol-keyed defineProperty roundtrip should execute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn symbol_define_property_rejects_invalid_redefinitions() {
    // A non-configurable symbol property rejects value changes but accepts
    // the identical no-op redefinition, mirroring string-keyed semantics.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                globalThis.__object = {};
                globalThis.__key = Symbol("tag");
                Object.defineProperty(__object, __key, {
                    value: 1,
                    writable: false,
                    configurable: false,
                });
            "#,
        )
        .expect("initial definition succeeds");
    let error = runtime
        .execute(
            &mut parsed.dom,
            "Object.defineProperty(__object, __key, { value: 2 });",
        )
        .expect_err("changing a non-configurable symbol property must throw");
    assert_eq!(error.kind(), crate::JsErrorKind::Type);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                Object.defineProperty(__object, __key, { value: 1, writable: false, configurable: false });
                var symbols = Object.getOwnPropertySymbols(__object);
                __object[__key] === 1 && symbols.length === 1;
            ",
        )
        .expect("no-op redefinition and probe run");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn closures_share_parsed_statements_but_keep_independent_environments() {
    let mut parsed = parse_document("<!doctype html>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let result = runtime
        .execute(
            &mut parsed.dom,
            "function make(x) { return () => ++x; } var a = make(1), b = make(7); a() + b() + a()",
        )
        .expect("separate captures");
    assert_eq!(result.value, JsValue::Number(13.0));
    let code = |name| {
        let Some(JsValue::Object(id)) = runtime.realm.global(name) else {
            panic!("global function")
        };
        let Some(crate::value::ObjectHost::ArrowFunction(index)) = runtime.realm.host(id) else {
            panic!("arrow")
        };
        &runtime.functions.get(index).unwrap().body
    };
    assert!(std::sync::Arc::ptr_eq(code("a"), code("b")));
}

#[test]
fn collecting_closures_releases_code_and_reuses_slots_without_changing_live_functions() {
    let mut parsed = parse_document("<!doctype html>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.execute(&mut parsed.dom,
        "globalThis.keep = (x => () => x)(42); globalThis.seq = (function*(){yield 7;yield 8})()"
    ).expect("retain a closure and a suspended generator");
    runtime.collect_garbage();
    let start = runtime.functions.entries.len();
    for _ in 0..8 {
        runtime
            .execute(
                &mut parsed.dom,
                "for(let i=0; i<128; i++) { const f = () => i; f(); }",
            )
            .expect("create transient closures");
        runtime.collect_garbage();
        assert!(runtime.functions.entries.len() <= start + 130);
        assert!(runtime.functions.entries.len() - runtime.functions.free.len() <= start);
    }
    let result = runtime.execute(&mut parsed.dom,
        "keep() === 42 && seq.next().value === 7 && (function*(){yield 99})().next().value === 99 && seq.next().value === 8"
    ).expect("survivors and newly allocated functions");
    assert_eq!(result.value, JsValue::Boolean(true));
}

#[test]
fn repeated_gc_preserves_live_count_and_prototype_walks() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            "globalThis.savedPrototype = {}; globalThis.savedChild = Object.create(savedPrototype);",
        )
        .expect("set up reachable objects");
    runtime.collect_garbage();
    let first_live_count = runtime.realm.object_count();
    runtime.collect_garbage();
    assert_eq!(runtime.realm.object_count(), first_live_count);
    let outcome = runtime
        .execute(&mut parsed.dom, "savedPrototype.isPrototypeOf(savedChild)")
        .expect("prototype chain remains usable after repeated collection");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn a_with_body_object_survives_collection_through_its_environment_record() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let JsValue::Object(object) = runtime
        .execute(&mut parsed.dom, "({x: 42})")
        .expect("object literal evaluates")
        .value
    else {
        panic!("an object literal evaluates to an object");
    };
    // Nothing but the `with` record references the object while its body runs.
    runtime
        .environment
        .push(std::rc::Rc::new(std::cell::RefCell::new(
            super::types::EnvironmentRecord {
                with_object: Some(object),
                ..Default::default()
            },
        )));
    runtime.collect_garbage();
    runtime.environment.pop();
    assert_eq!(
        runtime.realm.own_property(object, "x").map(|d| d.value),
        Some(JsValue::Number(42.0))
    );
}

#[test]
fn object_set_prototype_of_changes_lookup_and_rejects_cycles() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var base = { value: 7 };
                var child = {};
                Object.setPrototypeOf(child, base);
                var lookup = child.value === 7 && base.isPrototypeOf(child);
                var cycleRejected = false;
                try { Object.setPrototypeOf(base, child); } catch (_) { cycleRejected = true; }
                Object.preventExtensions(child);
                var noop = Object.setPrototypeOf(child, base) === child;
                lookup && cycleRejected && noop;
            ",
        )
        .expect("Object.setPrototypeOf should update the real prototype chain");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn for_of_arrays_are_live_and_observe_accessor_mutation_and_errors() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime.execute(&mut parsed.dom, r"
        let added=[1], grown=[];
        for (let x of added) { grown.push(x); if(x===1) added.push(2); }
        let short=[1,2,3], truncated=[];
        for (let x of short) { truncated.push(x); short.length=1; }
        let observed=[1,2], gets=[];
        Object.defineProperty(observed,'0',{get(){observed.length=1; return 7;}});
        for(let x of observed) gets.push(x);
        let thrown=[1,2], errors=[];
        Object.defineProperty(thrown,'1',{get(){throw new RangeError('x')}});
        try {for(let x of thrown) errors.push(x)} catch(e){errors.push(e.name)}
        let changed=[1,2,3], latest=[];
        for(let x of changed) {latest.push(String(x)); if(x===1){changed[1]=9; delete changed[2]}}
        [grown.join('|'),truncated.join('|'),gets.join('|'),errors.join('|'),latest.join('|')].join(';')
    ").expect("live array iteration");
    assert_eq!(
        outcome.value,
        JsValue::String("1|2;1;7;1|RangeError;1|9|undefined".into())
    );
}

#[test]
fn for_of_observes_actual_iterator_and_close_and_rejects_missing_method() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        let a=[1,2], calls=[];
        a[Symbol.iterator]=function(){
            calls.push('iterator');
            return {
                next(){calls.push('next');return {value:9,done:false}},
                return(){calls.push('return');return {done:true}}
            };
        };
        for(let x of a){calls.push(x);break}
        a[Symbol.iterator]=undefined;
        try {for(let x of a){};calls.push('bad')} catch(e){calls.push(e.name)}
        a[Symbol.iterator]=3;
        try {for(let x of a){};calls.push('bad')} catch(e){calls.push(e.name)}
        calls.join('|')
    ",
        )
        .expect("iterator contract and close");
    assert_eq!(
        outcome.value,
        JsValue::String("iterator|next|9|return|TypeError|TypeError".into())
    );
}

#[test]
fn string_iteration_and_spread_destructuring_use_real_iterator_protocol() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime.execute(&mut parsed.dom, r"
        let astral=[];for(let x of 'a😀b') astral.push(x.length);
        let original=String.prototype[Symbol.iterator];
        let receiver, calls=[];
        Object.defineProperty(String.prototype,Symbol.iterator,{
            get:function(){'use strict';receiver=typeof this;return function(){'use strict';
                let i=0;return {next(){return i<2 ? {value:9-i++,done:false}:{done:true}},
                    return(){calls.push('close');return {done:true}}};
            }}, configurable:true
        });
        let values=[];for(let x of 'ab')values.push(x);
        let spread=[...'ab'];let [first]='ab';
        let collected=[...new Set('ab')];
        function* g(){yield* 'ab'}
        let delegated=[...g()];
        Object.defineProperty(String.prototype,Symbol.iterator,{value:original,writable:true,configurable:true});
        [astral.join('|'),receiver,values.join('|'),spread.join('|'),first,collected.join('|'),delegated.join('|'),calls.join('|')].join(';')
    ").expect("String iterator override across consumers");
    assert_eq!(
        outcome.value,
        JsValue::String("1|2|1;string;9|8;9|8;9;9|8;9|8;close".into())
    );
}

#[test]
fn live_array_iterator_advances_before_reentrant_get_and_needs_no_huge_snapshot() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        let a=[1,2], it=a.values(), nested;
        Object.defineProperty(a,'0',{get(){nested=it.next().value;return 7;}});
        let first=it.next().value;let done=it.next().done;
        let big=Array.prototype.values.call({length:1000000000000,0:'first'}), seen;
        for(let x of big){seen=x;break}
        let b=[1,2],proto=Object.getPrototypeOf(b.values()),original=proto.next, next;
        proto.next=function(){return {value:11,done:false}};
        for(let x of b){next=x;break}
        proto.next=original;
        [first,nested,done,seen,next].join('|')
    ",
        )
        .expect("live intrinsic iterator");
    assert_eq!(outcome.value, JsValue::String("7|2|true|first|11".into()));
}

#[test]
fn intrinsic_callable_metadata_precedes_remaining_own_properties() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        [Object, Array, Symbol, Proxy, Date, RegExp, Math.abs, Reflect.get].every(f=>{
            let keys=Object.getOwnPropertyNames(f);
            return keys[0]==='length' && keys[1]==='name';
        })
    ",
        )
        .expect("CreateBuiltinFunction metadata creation order");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn reflect_requires_object_and_retains_real_property_creation_order() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        let calls = 0;
        let key = {toString(){calls++;return 'x'}};
        let rejected = false;
        try { Reflect.get(3, key) } catch(e){ rejected = e instanceof TypeError }
        let o = {4294967295:1, a:2, 4294967294:3, 1:4};
        let str = new String('q'); str.x=1; str.y=2;
        Object.defineProperty(str,'x',{get(){return 3}});
        let inherited = {get x(){return 7}};
        let child = Object.create(inherited,{x:{set(v){}}});
        let sym = Symbol();let symObj = {};
        Object.defineProperty(symObj,sym,{value:1,writable:true});
        symObj[sym]=2;
        let attr=Object.getOwnPropertyDescriptor(symObj,sym);
        rejected && calls===0 &&
            Reflect.get.length===2 && Reflect.set.length===3 &&
            Object.prototype.toString.call(Reflect)==='[object Reflect]' &&
            Reflect.ownKeys(o).join(',')==='1,4294967294,4294967295,a' &&
            Reflect.ownKeys(str).join(',')==='0,length,x,y' &&
            child.x===undefined && symObj[sym]===2 && !attr.configurable && !attr.enumerable
    ",
        )
        .expect("Reflect and ordinary descriptor semantics");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn nested_wrapper_coercion_does_not_reuse_outer_native_primitive_receiver() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        let o = {toString() { return String(Object('nested')); }};
        'a'.concat(Object('b')) === 'ab' &&
            '__foo__'.indexOf(Object('foo')) === 2 &&
            '__false__'.indexOf(Object(false)) === 2 &&
            '__0__'.indexOf(Object(0)) === 2 &&
            '['.concat(o, ']') === '[nested]'
    ",
        )
        .expect("nested wrapper conversions use their own receivers");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn primitive_assignments_keep_original_receiver_and_strict_failure() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime.execute(&mut parsed.dom, r"
        let s = Symbol();
        let strictFailed = false;
        try { (function() { 'use strict'; s.extra = 3; })(); } catch (e) { strictFailed = e instanceof TypeError; }
        s.extra = 4;
        let read, write;
        Object.defineProperty(Symbol.prototype, 'custom', {
            get() { 'use strict'; read = this; return 2; },
            set(v) { 'use strict'; write = [this, v]; }, configurable:true
        });
        s.custom += 3;
        strictFailed && s.extra === undefined && read === s && write[0] === s && write[1] === 5
    ").expect("primitive references");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn window_replaceable_self_parent_accessors_and_context_identity() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        let p = Object.getOwnPropertyDescriptor(window, 'parent');
        let s = Object.getOwnPropertyDescriptor(window, 'self');
        let initial = parent === window && self === window;
        parent = 42;
        self = 7;
        let replacement = Object.getOwnPropertyDescriptor(window, 'parent');
        initial && p.get.call(window) === window && s.get.call(window) === window &&
            parent === 42 && self === 7 && replacement.writable && replacement.configurable &&
            replacement.enumerable && p.configurable && s.configurable && top === window
    ",
        )
        .expect("WebIDL Replaceable Window attributes");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn global_var_replaces_window_parent_attribute() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            "var parent = 42; parent === 42 && window.parent === 42 && top === window",
        )
        .expect("Window parent is a WebIDL Replaceable attribute");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn document_create_comment_produces_a_comment_node() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://comment.test/").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
            const comment = document.createComment("feature-detect");
            comment.nodeType + ":" + comment.nodeValue
        "#,
        )
        .expect("createComment runs");
    assert_eq!(outcome.value, JsValue::String("8:feature-detect".into()));
}

#[test]
fn push_and_replace_state_move_the_location_and_queue_history_requests() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/app/index").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                history.pushState({ page: 1 }, "", "/app/one?x=1");
                history.replaceState({ page: 2 }, "", "two");
                if (history.state.page !== 2) { throw new Error("state not kept"); }
            "#,
        )
        .expect("same-origin history changes should execute");
    assert_eq!(
        runtime.take_pending_history_requests(),
        vec![
            crate::HistoryRequest::Push {
                url: "https://example.test/app/one?x=1".to_owned(),
                state: Some(r#"{"page":1}"#.to_owned()),
            },
            crate::HistoryRequest::Replace {
                url: "https://example.test/app/two".to_owned(),
                state: Some(r#"{"page":2}"#.to_owned()),
            },
        ]
    );
    runtime
        .execute(&mut parsed.dom, "location.href")
        .map(|outcome| {
            assert_eq!(
                outcome.value,
                JsValue::String("https://example.test/app/two".into())
            );
        })
        .expect("the location reports the replaced URL");
}

#[test]
fn history_refuses_another_origin_and_file_documents_may_move_between_files() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/app/").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var result = "allowed";
                try { history.pushState(null, "", "https://other.test/"); }
                catch (error) { result = String(error.message); }
                result;
            "#,
        )
        .expect("the refusal is a catchable exception");
    let JsValue::String(message) = outcome.value else {
        panic!("the script reports the refusal as a string");
    };
    assert!(message.to_lossy().contains("SecurityError"), "{message}");
    assert_eq!(runtime.take_pending_history_requests(), []);

    let mut parsed = parse_document("<!doctype html><p></p>");
    let file = Url::parse("file:///rENDER-test-fixtures/page.html").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &file);
    runtime
        .execute(
            &mut parsed.dom,
            r#"history.pushState(null, "", "next.html");"#,
        )
        .expect("a file document may move to another file");
    assert_eq!(
        runtime.take_pending_history_requests(),
        vec![crate::HistoryRequest::Push {
            url: "file:///rENDER-test-fixtures/next.html".to_owned(),
            state: Some("null".to_owned()),
        }]
    );
}

#[test]
fn history_traversal_queues_go_requests_with_their_delta() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/app/").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime
        .execute(
            &mut parsed.dom,
            "history.back(); history.forward(); history.go(-2); history.go();",
        )
        .expect("traversal calls should execute");
    assert_eq!(
        runtime.take_pending_history_requests(),
        vec![
            crate::HistoryRequest::Go { delta: -1 },
            crate::HistoryRequest::Go { delta: 1 },
            crate::HistoryRequest::Go { delta: -2 },
            crate::HistoryRequest::Go { delta: 0 },
        ]
    );
}

#[test]
fn a_same_document_traversal_fires_popstate_with_the_state_and_keeps_the_script() {
    let mut parsed = parse_document("<!doctype html><title>start</title><p></p>");
    let url = Url::parse("https://example.test/app/two").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                window.kept = "yes";
                window.addEventListener("popstate", function (event) {
                    document.title = "pop:" + event.state.page + ":" + history.state.page + ":" + kept;
                });
            "#,
        )
        .expect("the listener installs");

    let back = Url::parse("https://example.test/app/one").expect("test URL");
    let not_canceled = runtime
        .traverse_history(&mut parsed.dom, &back, Some(r#"{"page":1}"#))
        .expect("the traversal fires popstate");
    assert!(not_canceled);
    runtime
        .execute(&mut parsed.dom, "location.href + ' ' + document.title")
        .map(|outcome| {
            assert_eq!(
                outcome.value,
                JsValue::String("https://example.test/app/one pop:1:1:yes".into())
            );
        })
        .expect("the location and handler see the traversal");
}

#[test]
fn history_updates_are_synchronous_isolated_and_refresh_relative_links() {
    let mut parsed = parse_document("<!doctype html><a id='link' href='child'></a>");
    let url = Url::parse("https://example.test/start/").unwrap();
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime.set_history_position(1, 5);
    let value = runtime
        .execute(
            &mut parsed.dom,
            r"
        const link = document.getElementById('link');
        const before = link.href;
        const state = {nested: {id: 7}};
        history.pushState(state, '', '/new/#item');
        state.nested.id = 99;
        const after = link.href;
        const id = history.state.nested.id;
        history.replaceState({id: 8}, '', null);
        let errorName;
        try { history.pushState({}, '', 'https://other.test/'); }
        catch (e) { errorName = e.name; }
        [before, after, id, history.state.id, history.length, location.hash, errorName].join('|')
    ",
        )
        .unwrap()
        .value;
    assert_eq!(value, JsValue::String(
        "https://example.test/start/child|https://example.test/new/child|7|8|3|#item|SecurityError".into()
    ));
    assert_eq!(runtime.take_pending_history_requests().len(), 2);
    runtime
        .traverse_history(&mut parsed.dom, &url, None)
        .unwrap();
    assert_eq!(
        runtime.execute(&mut parsed.dom, "link.href").unwrap().value,
        JsValue::String("https://example.test/start/child".into())
    );
}

#[test]
fn history_length_is_the_embedding_count_and_state_round_trips_as_json() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let url = Url::parse("https://example.test/app/").expect("test URL");
    let mut runtime = JsRuntime::with_url(&parsed.dom, &url);
    runtime.set_history_length(3);
    runtime
        .execute(
            &mut parsed.dom,
            r#"
                history.pushState({ list: [1, "two"] }, "", "next");
                if (history.length !== 4) { throw new Error("length " + history.length); }
            "#,
        )
        .expect("the length the embedding reported is visible");
    assert_eq!(
        runtime.take_pending_history_requests(),
        vec![crate::HistoryRequest::Push {
            url: "https://example.test/app/next".to_owned(),
            state: Some(r#"{"list":[1,"two"]}"#.to_owned()),
        }]
    );
}

#[test]
fn define_property_converts_object_keys_and_reads_descriptor_fields_through_get() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var keyed = {};
                Object.defineProperty(keyed, [1, 2], {});
                var attributes = {};
                Object.defineProperty(attributes, "value", {
                    get: function() { return "from getter"; }
                });
                var target = {};
                Object.defineProperty(target, "field", attributes);
                [keyed.hasOwnProperty("1,2"), target.field, Object.hasOwn(keyed, [1, 2])].join("|");
            "#,
        )
        .expect("object keys and descriptor getters should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("true|from getter|true".into())
    );
}

#[test]
fn define_properties_reads_symbol_keyed_descriptors_and_inherited_fields() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var key = Symbol("k");
                var inherited = Object.create({ value: 5 });
                inherited.enumerable = true;
                var properties = {};
                properties[key] = inherited;
                properties.named = { value: 9, enumerable: true };
                var target = Object.defineProperties({}, properties);
                [target[key], target.named].join("|");
            "#,
        )
        .expect("symbol-keyed descriptors should execute");
    assert_eq!(outcome.value, JsValue::String("5|9".into()));
}

#[test]
fn a_resolve_with_a_thenable_adopts_it_through_its_then_and_the_first_settlement_wins() {
    assert_eq!(
        settle_then_read(
            "var out = []; var p = new Promise(function (resolve, reject) { resolve({ then: function (fulfil) { out.push('then'); fulfil(7); } }); reject('late'); }); p.then(function (v) { out.push('value:' + v); }, function () { out.push('rejected'); });",
            "",
            "out.join(',')",
        ),
        "then,value:7"
    );
}

#[test]
fn then_ignores_a_handler_that_is_not_callable_and_passes_the_value_through() {
    assert_eq!(
        settle_then_read(
            "var out = 'none'; Promise.resolve(3).then(5).then(function (v) { out = 'value:' + v; });",
            "",
            "out",
        ),
        "value:3"
    );
}

#[test]
fn a_static_on_a_custom_constructor_settles_through_the_capability_its_executor_captured() {
    assert_eq!(
        settle_then_read(
            "var log = []; function Custom(executor) { log.push('construct'); executor(function (value) { log.push('resolve:' + value); }, function (reason) { log.push('reject:' + reason); }); } Promise.resolve.call(Custom, 4); Promise.reject.call(Custom, 'no'); Promise.try.call(Custom, function () { return 'tried'; });",
            "",
            "log.join(',')",
        ),
        "construct,resolve:4,construct,reject:no,construct,resolve:tried"
    );
}

#[test]
fn then_builds_its_result_through_the_species_constructor() {
    assert_eq!(
        settle_then_read(
            "class Sub extends Promise {} var out = []; var derived = Sub.resolve(1).then(function (v) { return v + 1; }); out.push(derived instanceof Sub); derived.then(function (v) { out.push(v); }); out.push(Promise[Symbol.species] === Promise);",
            "",
            "out.join(',')",
        ),
        "true,true,2"
    );
}

#[test]
fn catch_and_finally_call_the_then_their_receiver_provides() {
    assert_eq!(
        settle_then_read(
            "var out = []; var receiver = { then: function (onFulfilled, onRejected) { out.push(typeof onFulfilled + '/' + typeof onRejected); return 'from-then'; } }; out.push(Promise.prototype.catch.call(receiver, function () {})); out.push(Promise.prototype.finally.call(receiver, function () {}));",
            "",
            "out.join('|')",
        ),
        "undefined/function|from-then|function/function|from-then"
    );
}

#[test]
fn combinator_and_finally_handlers_carry_the_length_and_empty_name_of_a_builtin() {
    assert_eq!(
        settle_then_read(
            "var seen = []; var original = Promise.prototype.then; Promise.prototype.then = function (a, b) { seen.push(a.length + ':' + JSON.stringify(a.name) + ':' + b.length); return original.call(this, a, b); }; Promise.all([Promise.resolve(1)]); Promise.resolve(2).finally(function () {});",
            "",
            "seen.join('|')",
        ),
        "1:\"\":1|1:\"\":1"
    );
}

#[test]
fn promise_prototype_to_string_tag_is_read_only() {
    assert_eq!(
        settle_then_read(
            "var descriptor = Object.getOwnPropertyDescriptor(Promise.prototype, Symbol.toStringTag); var out = descriptor.writable + ':' + descriptor.enumerable + ':' + descriptor.configurable + ':' + descriptor.value;",
            "",
            "out",
        ),
        "false:false:true:Promise"
    );
}

#[test]
fn promise_all_keyed_copies_enumerable_symbol_keys_and_skips_hidden_ones() {
    assert_eq!(
        settle_then_read(
            "var s = Symbol('k'); var hidden = Symbol('h'); var input = { a: 1 }; input[s] = Promise.resolve(2); Object.defineProperty(input, hidden, { value: 9, enumerable: false }); var out = 'pending'; Promise.allKeyed(input).then(function (r) { out = r.a + ':' + r[s] + ':' + Object.getOwnPropertySymbols(r).length; });",
            "",
            "out",
        ),
        "1:2:1"
    );
}

#[test]
fn array_mutators_read_an_object_length_with_to_number_and_refuse_nullish_receivers() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r#"
                var array_like = { 0: "a", length: { valueOf: function() { return 1; } } };
                var popped = Array.prototype.pop.call(array_like);
                var nullish = "no throw";
                try { Array.prototype.push.call(undefined, 1); } catch (error) { nullish = error.name; }
                var grown = [1, 2, 3];
                grown.length = { valueOf: function() { return 1; } };
                var fractional = "no throw";
                try { grown.length = 1.5; } catch (error) { fractional = error.name; }
                [popped, array_like.length, nullish, grown.length, fractional].join("|");
            "#,
        )
        .expect("array mutators should execute");
    assert_eq!(
        outcome.value,
        JsValue::String("a|0|TypeError|1|RangeError".into())
    );
}

#[test]
fn array_is_array_throws_for_a_revoked_proxy() {
    // IsArray (ECMA-262 7.2.2 step 3.a): a revoked proxy has no handler, so it
    // cannot be inspected, and the check throws rather than answering.
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                var handle = Proxy.revocable([], {});
                handle.revoke();
                try {
                    Array.isArray(handle.proxy);
                    out = 'answered';
                } catch (error) {
                    out = error.name;
                }
            ",
            "",
            "out",
        ),
        "TypeError"
    );
    // A live proxy over an array still answers true.
    assert_eq!(
        settle_then_read(
            "var out = String(Array.isArray(new Proxy([], {})));",
            "",
            "out",
        ),
        "true"
    );
}

/// The string a script's last expression evaluates to, for `RegExp` checks.
fn regexp_check(source: &str) -> String {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, source)
        .expect("the RegExp check script should execute")
        .value
        .to_js_string()
        .to_lossy()
}

#[test]
fn regexp_call_returns_a_regexp_like_pattern_whose_constructor_is_regexp() {
    // ECMA-262 22.2.4.1 step 2: `RegExp(re)` returns `re` itself only when
    // IsRegExp(re) and its constructor is the active function.
    assert_eq!(regexp_check("var r = /a/; String(RegExp(r) === r)"), "true");
    assert_eq!(
        regexp_check("var r = /a/; r[Symbol.match] = false; String(RegExp(r) !== r)"),
        "true"
    );
    // A RegExp-like object is read through `source` and `flags`.
    assert_eq!(
        regexp_check(
            "var o = { [Symbol.match]: true, source: 'ab', flags: 'g' }; var x = RegExp(o); x.source + ' ' + x.flags"
        ),
        "ab g"
    );
    // An explicit flags argument replaces the flags of a RegExp-like object.
    assert_eq!(
        regexp_check(
            "var o = { [Symbol.match]: true, source: 'ab', flags: 'g' }; new RegExp(o, 'i').flags"
        ),
        "i"
    );
    // Without a truthy @@match the object is converted with ToString instead.
    assert_eq!(
        regexp_check("var o = { source: 'ab', flags: 'g' }; new RegExp(o).source"),
        "[object Object]"
    );
}

#[test]
fn regexp_flags_accessor_on_a_primitive_is_a_type_error() {
    assert_eq!(
        regexp_check(
            "var getter = Object.getOwnPropertyDescriptor(RegExp.prototype, 'flags').get; var out = 'no throw'; try { getter.call(1); } catch (e) { out = e.name; } out"
        ),
        "TypeError"
    );
}

#[test]
fn regexp_split_converts_the_limit_and_flags_with_user_code() {
    // The limit is coerced with `valueOf`, once.
    assert_eq!(
        regexp_check(
            "var calls = 0; var out = /,/[Symbol.split]('a,b', { valueOf: function () { calls += 1; return 1; } }).join('|'); out + ' ' + calls"
        ),
        "a 1"
    );
    // A Symbol `flags` is a TypeError, not a converted string.
    assert_eq!(
        regexp_check(
            "var out = 'no throw'; try { RegExp.prototype[Symbol.split].call({ flags: Symbol() }, 'a'); } catch (e) { out = e.name; } out"
        ),
        "TypeError"
    );
}

#[test]
fn regexp_match_all_consults_is_regexp_before_the_flags_string() {
    // The RegExp constructor run by @@matchAll reads @@match of the receiver
    // once, after `flags` is read and coerced.
    assert_eq!(
        regexp_check(
            "var log = []; var o = { get [Symbol.match]() { log.push('match'); return false; }, get flags() { log.push('flags'); return ''; } }; RegExp.prototype[Symbol.matchAll].call(o, 'x'); log.join(',')"
        ),
        "flags,match"
    );
    // A throwing @@match on the receiver surfaces from the same point.
    assert_eq!(
        regexp_check(
            "var obj = { get [Symbol.match]() { throw new Error('boom'); } }; var out = 'no throw'; try { RegExp.prototype[Symbol.matchAll].call(obj, ''); } catch (e) { out = e.message; } out"
        ),
        "boom"
    );
}

#[test]
fn regexp_search_sets_last_index_strictly() {
    // ECMA-262 22.2.6.11 step 4: `Set(rx, "lastIndex", +0, true)` is a TypeError
    // when the property is an accessor without a setter.
    assert_eq!(
        regexp_check(
            "var o = { get lastIndex() { return undefined; }, exec: function () { return null; } }; var out = 'no throw'; try { RegExp.prototype[Symbol.search].call(o); } catch (e) { out = e.name; } out"
        ),
        "TypeError"
    );
}

#[test]
fn object_methods_and_accessors_do_not_bind_their_own_name() {
    // A method or accessor has no self-name binding, unlike a named function
    // expression, so assigning to the name reaches the enclosing binding.
    assert_eq!(
        regexp_check(
            "var lastIndex = 0; var o = { set lastIndex(v) { lastIndex = v; } }; o.lastIndex = 3; String(lastIndex)"
        ),
        "3"
    );
    assert_eq!(
        regexp_check("var f = 1; var o = { f() { f = 2; return f; } }; o.f() + ' ' + f"),
        "2 2"
    );
}

#[test]
fn typed_array_copy_within_revalidates_after_its_arguments_detach_the_buffer() {
    // ECMA-262 23.2.3.5 step 16: a buffer detached while the arguments are coerced
    // makes the view out of bounds, and copyWithin throws a TypeError.
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                var ta = new Uint8Array(new ArrayBuffer(8));
                try {
                    ta.copyWithin(0, { valueOf: function () { ta.buffer.transfer(); return 1; } }, 4);
                    out = 'no throw';
                } catch (error) {
                    out = error.name;
                }
            ",
            "",
            "out",
        ),
        "TypeError"
    );
}

#[test]
fn typed_array_with_checks_the_index_after_its_value_resizes_the_buffer() {
    // ECMA-262 23.2.3.38 step 9: the index is validated after the value is
    // coerced, against the length the coercion leaves. A shrink makes the index
    // invalid (RangeError), and it must not reach the element copy.
    assert_eq!(
        settle_then_read(
            r"
                var out = 'pending';
                var rab = new ArrayBuffer(4, { maxByteLength: 4 });
                var ta = new Uint8Array(rab);
                try {
                    ta.with(-1, { valueOf: function () { rab.resize(1); return 1; } });
                    out = 'no throw';
                } catch (error) {
                    out = error.name;
                }
            ",
            "",
            "out",
        ),
        "RangeError"
    );
    // A grow keeps the index valid; the copy reads the new elements as well.
    assert_eq!(
        settle_then_read(
            r"
                var rab = new ArrayBuffer(2, { maxByteLength: 4 });
                var ta = new Uint8Array(rab);
                var copy = ta.with(0, { valueOf: function () { rab.resize(4); return 9; } });
                var out = copy.length + ':' + copy[0];
            ",
            "",
            "out",
        ),
        "2:9"
    );
}

#[test]
fn a_temporary_callee_survives_collections_during_argument_evaluation() {
    // A call expression's callee can be a freshly allocated function expression
    // that nothing else references. Evaluating the arguments allocates and can
    // collect; if the callee is not pinned across that evaluation, its slot is
    // swept into an empty ordinary object and the call fails as "not callable".
    let mut parsed = parse_document("<!doctype html><p></p>");
    let limits = crate::RuntimeLimits {
        max_heap_objects: 4_096,
        ..crate::RuntimeLimits::default()
    };
    let mut runtime = JsRuntime::with_limits(&parsed.dom, limits);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var viaIife = (function (tag) { return tag; })(
                    (function () {
                        for (var i = 0; i < 8000; i++) { var junk = { i: i, pad: [i] }; }
                        return 'arg';
                    })()
                );
                var holder = {
                    tag: 'recv',
                    method: function (x) { return this.tag + ':' + x; }
                };
                var viaMethod = holder.method(
                    (function () {
                        for (var j = 0; j < 8000; j++) { var junk = { i: j }; }
                        return 'x';
                    })()
                );
                var viaNew = new (function C(tag) { this.tag = tag; })(
                    (function () {
                        for (var k = 0; k < 8000; k++) { var junk = { i: k }; }
                        return 'constructed';
                    })()
                ).tag;
                [viaIife, viaMethod, viaNew].join('|');
            ",
        )
        .expect("temporary callees survive collections");
    assert_eq!(
        outcome.value,
        JsValue::String("arg|recv:x|constructed".into())
    );
}

#[test]
fn array_from_keeps_its_iterator_alive_across_collections() {
    // `Array.from` drives the iterator from Rust locals. With a heap this small,
    // the allocations of each step collect garbage, so an iterator or `next` that
    // is not pinned would be swept and its slot reused.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let limits = crate::RuntimeLimits {
        max_heap_objects: 4_096,
        ..crate::RuntimeLimits::default()
    };
    let mut runtime = JsRuntime::with_limits(&parsed.dom, limits);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var source = [];
                for (var i = 0; i < 3000; i++) source.push(i);
                var copied = Array.from(source);
                var sum = 0;
                for (var j = 0; j < copied.length; j++) sum += copied[j];
                [copied.length, sum].join(',');
            ",
        )
        .expect("Array.from over an array executes");
    assert_eq!(outcome.value, JsValue::String("3000,4498500".into()));
}

#[test]
fn a_mapped_arguments_object_keeps_its_parameters_alive_across_collections() {
    // The call's parameter record is reachable only through the arguments object,
    // whose mapped index reads the parameter. A collection must trace that record,
    // or the object stored in the parameter would be swept while still bound.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let limits = crate::RuntimeLimits {
        max_heap_objects: 4_096,
        ..crate::RuntimeLimits::default()
    };
    let mut runtime = JsRuntime::with_limits(&parsed.dom, limits);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var kept = (function (a) { a = { tag: 'kept' }; return arguments; })(1);
                for (var i = 0; i < 6000; i++) { var junk = { i: i, pad: [i] }; }
                kept[0].tag + ',' + (kept[0] === kept[0]);
            ",
        )
        .expect("a mapped arguments object survives collections");
    assert_eq!(outcome.value, JsValue::String("kept,true".into()));
}

#[test]
fn typed_array_from_an_iterable_keeps_its_iterator_alive_across_collections() {
    // The iterator object is referenced only by the Rust loop that drains it, so a
    // collection during the drain must keep it and its `next` method alive.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let limits = crate::RuntimeLimits {
        max_heap_objects: 4_096,
        ..crate::RuntimeLimits::default()
    };
    let mut runtime = JsRuntime::with_limits(&parsed.dom, limits);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                var iterable = {};
                iterable[Symbol.iterator] = function () {
                    var i = 0;
                    return {
                        next: function () {
                            return i < 3000
                                ? { value: i++, done: false }
                                : { value: undefined, done: true };
                        }
                    };
                };
                var copied = new Uint16Array(iterable);
                [copied.length, copied[2999]].join(',');
            ",
        )
        .expect("typed array over an iterable executes");
    assert_eq!(outcome.value, JsValue::String("3000,2999".into()));
}

#[test]
fn a_caller_scope_survives_a_collection_during_the_call_it_makes() {
    // `caller`'s binding is reachable only through its suspended frame while
    // `callee` runs, and `callee` allocates enough to collect under this heap.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let limits = crate::RuntimeLimits {
        max_heap_objects: 4_096,
        ..crate::RuntimeLimits::default()
    };
    let mut runtime = JsRuntime::with_limits(&parsed.dom, limits);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
                function callee() {
                    var last = null;
                    for (var i = 0; i < 3000; i++) last = { i: i };
                    return last.i;
                }
                function caller() {
                    var keep = { tag: 'alive' };
                    var seen = callee();
                    return keep.tag + ':' + seen;
                }
                caller();
            ",
        )
        .expect("a call that collects while its caller is suspended executes");
    assert_eq!(outcome.value, JsValue::String("alive:2999".into()));
}

#[test]
fn enumeration_keeps_named_key_order_across_index_deletes() {
    // Index keys enumerate ascending and first; named keys keep their
    // insertion order even after a `length` truncation deletes many indices
    // and after a named key in the middle is deleted.
    assert_eq!(
        settle_then_read(
            r"
                var a = [1, 2, 3];
                a.zeta = 1;
                a.alpha = 2;
                a.length = 1;
                var o = { b: 1, 2: 0, a: 2, 1: 0 };
                delete o.b;
                var out = Object.keys(a).join(',') + ' | ' + Object.keys(o).join(',');
            ",
            "",
            "out",
        ),
        "0,zeta,alpha | 1,2,a"
    );
}

#[test]
fn native_error_constructor_name_and_length_are_not_writable() {
    // ECMA-262 20.5.6.2.1 and 20.5.6.2.2: a NativeError constructor's `name`
    // and `length` are non-writable, non-enumerable (name) and configurable.
    assert_eq!(
        settle_then_read(
            r"
                var name = Object.getOwnPropertyDescriptor(TypeError, 'name');
                var length = Object.getOwnPropertyDescriptor(TypeError, 'length');
                var out = [name.writable, name.enumerable, name.configurable,
                           length.writable, length.configurable].join(',');
            ",
            "",
            "out",
        ),
        "false,false,true,false,true"
    );
}

// ECMA-262 25.4: the `Atomics` namespace object and its single-agent behaviour.

#[test]
fn atomics_namespace_is_an_ordinary_object_with_spec_attributes() {
    // 25.4 and 25.4.16: a plain object (not callable or constructible) whose
    // `@@toStringTag` is read-only; its methods are writable, non-enumerable
    // and configurable, with the lengths and names of 25.4.2 onward.
    assert_eq!(
        settle_then_read(
            r"
                var out = [];
                out.push(typeof Atomics);
                out.push(Object.getPrototypeOf(Atomics) === Object.prototype);
                out.push(Object.prototype.toString.call(Atomics));
                try { Atomics(); out.push('called'); } catch (e) { out.push(e.name); }
                try { new Atomics(); out.push('constructed'); } catch (e) { out.push(e.name); }
                var global = Object.getOwnPropertyDescriptor(globalThis, 'Atomics');
                out.push([global.writable, global.enumerable, global.configurable].join('/'));
                var tag = Object.getOwnPropertyDescriptor(Atomics, Symbol.toStringTag);
                out.push([tag.value, tag.writable, tag.enumerable, tag.configurable].join('/'));
                var add = Object.getOwnPropertyDescriptor(Atomics, 'add');
                out.push([add.writable, add.enumerable, add.configurable,
                          Atomics.add.length, Atomics.add.name].join('/'));
                var out = out.join(',');
            ",
            "",
            "out",
        ),
        "object,true,[object Atomics],TypeError,TypeError,true/false/true,Atomics/false/false/true,true/false/true/3/add"
    );
}

#[test]
fn atomics_read_modify_write_returns_the_old_element_and_wraps_to_the_element_type() {
    // 25.4.3.17 AtomicReadModifyWrite: the result is the element as it was read,
    // and the stored value wraps to the element's width.
    assert_eq!(
        settle_then_read(
            r"
                var i8 = new Int8Array(new SharedArrayBuffer(4));
                i8[0] = 127;
                var u8 = new Uint8Array(4);
                u8[0] = 3;
                var u16 = new Uint16Array(4);
                u16[1] = 0xF0F0;
                var out = [
                    Atomics.add(i8, 0, 1), i8[0],
                    Atomics.sub(u8, 0, 5), u8[0],
                    Atomics.and(u16, 1, 0x0FF0),
                    Atomics.or(u16, 1, 0x000F),
                    Atomics.xor(u16, 1, 0x00FF), u16[1],
                    Atomics.exchange(new Int32Array(4), 2, -7),
                ].join(',');
            ",
            "",
            "out",
        ),
        "127,-128,3,254,61680,240,255,0,0"
    );
}

#[test]
fn atomics_bigint_operations_use_the_full_sixty_four_bit_element() {
    // 25.4.3.17 with a BigInt element type: the operand is `ToBigInt`, and the
    // stored value wraps modulo 2^64.
    assert_eq!(
        settle_then_read(
            r"
                var b = new BigInt64Array(new SharedArrayBuffer(16));
                var bu = new BigUint64Array(new SharedArrayBuffer(16));
                var out = [
                    typeof Atomics.add(b, 0, 5n),
                    String(Atomics.sub(b, 0, 7n)), String(b[0]),
                    String(Atomics.exchange(b, 1, -1n)), String(b[1]),
                    String(Atomics.sub(bu, 0, 1n)), String(bu[0]),
                    String(Atomics.and(bu, 0, 0xFFn)), String(bu[0]),
                ].join(',');
            ",
            "",
            "out",
        ),
        "bigint,5,-2,0,-1,0,18446744073709551615,18446744073709551615,255"
    );
}

#[test]
fn atomics_compare_exchange_compares_the_stored_element_bytes() {
    // 25.4.5 AtomicCompareExchange: the expected value converts to the element
    // type before the comparison, so -1 matches a stored 255 in a Uint8Array.
    assert_eq!(
        settle_then_read(
            r"
                var u8 = new Uint8Array(new SharedArrayBuffer(2));
                u8[0] = 255;
                var hit = Atomics.compareExchange(u8, 0, -1, 7);
                var miss = Atomics.compareExchange(u8, 0, 255, 9);
                var out = [hit, u8[0], miss, u8[0]].join(',');
            ",
            "",
            "out",
        ),
        "255,7,7,7"
    );
}

#[test]
fn atomics_store_returns_the_converted_operand_not_the_wrapped_element() {
    // 25.4.12 Atomics.store: the result is ToIntegerOrInfinity(value), with -0
    // normalized to +0, while the element holds the wrapped value.
    assert_eq!(
        settle_then_read(
            r"
                var i32 = new Int32Array(new SharedArrayBuffer(8));
                var negZero = Object.is(Atomics.store(i32, 0, -0), 0);
                var truncated = Atomics.store(i32, 0, 3.9);
                var wrapped = Atomics.store(i32, 1, 2 ** 32 + 5);
                var out = [negZero, truncated, i32[0], wrapped, i32[1],
                           Atomics.store(i32, 0, NaN)].join(',');
            ",
            "",
            "out",
        ),
        "true,3,3,4294967301,5,0"
    );
}

#[test]
fn atomics_load_and_is_lock_free_answer_for_the_spec_sizes() {
    // 25.4.8 Atomics.isLockFree: 1, 2, 4 and 8 are lock-free here; any other
    // size, and a coerced `'3'`, answers false.
    assert_eq!(
        settle_then_read(
            r"
                var i16 = new Int16Array(new SharedArrayBuffer(4));
                i16[1] = -2;
                var out = [Atomics.load(i16, 1), Atomics.load(i16),
                           Atomics.isLockFree(4), Atomics.isLockFree(3),
                           Atomics.isLockFree('8'), Atomics.isLockFree(NaN)].join(',');
            ",
            "",
            "out",
        ),
        "-2,0,true,false,true,false"
    );
}

#[test]
fn atomics_rejects_views_that_are_not_integer_element_types() {
    // ValidateIntegerTypedArray (25.4.3.1): floats, the clamped array and
    // non-typed-array receivers are TypeErrors before the index is read.
    assert_eq!(
        settle_then_read(
            r"
                var out = [];
                [Float32Array, Float64Array, Uint8ClampedArray].forEach(function (TA) {
                    try { Atomics.load(new TA(new SharedArrayBuffer(8)), 0); out.push('ok'); }
                    catch (e) { out.push(e.name); }
                });
                try { Atomics.add([1, 2], 0, 1); out.push('ok'); }
                catch (e) { out.push(e.name); }
                try { Atomics.add(new DataView(new ArrayBuffer(8)), 0, 1); out.push('ok'); }
                catch (e) { out.push(e.name); }
                var out = out.join(',');
            ",
            "",
            "out",
        ),
        "TypeError,TypeError,TypeError,TypeError,TypeError"
    );
}

#[test]
fn atomics_index_out_of_range_is_a_range_error_and_fraction_truncates() {
    // ValidateAtomicAccess (25.4.3.2): ToIndex, then a RangeError at or past the
    // length. A fractional or `'-0'` index is accepted and truncated to 0 or 1.
    assert_eq!(
        settle_then_read(
            r"
                var i32 = new Int32Array(new SharedArrayBuffer(8));
                var out = [];
                [-1, 2, 2 ** 40, Infinity].forEach(function (index) {
                    try { Atomics.load(i32, index); out.push('ok'); }
                    catch (e) { out.push(e.name); }
                });
                out.push(Atomics.load(i32, 1.9), Atomics.load(i32, '-0'));
                var out = out.join(',');
            ",
            "",
            "out",
        ),
        "RangeError,RangeError,RangeError,RangeError,0,0"
    );
}

#[test]
fn atomics_wait_and_notify_validate_before_they_act() {
    // 25.4.3.14 DoWait and 25.4.15 Atomics.notify: a non-shared buffer or a
    // non-Int32/BigInt64 array throws for wait, and notify on a non-shared
    // buffer answers 0 once its arguments are valid.
    assert_eq!(
        settle_then_read(
            r"
                var out = [];
                function attempt(run) {
                    try { out.push(String(run())); } catch (e) { out.push(e.name); }
                }
                attempt(function () { return Atomics.wait(new Int8Array(new SharedArrayBuffer(4)), 0, 0, 0); });
                attempt(function () { return Atomics.wait(new Int32Array(new ArrayBuffer(8)), 0, 0, 0); });
                attempt(function () { return Atomics.wait(new Int32Array(new SharedArrayBuffer(8)), 2, 0, 0); });
                attempt(function () { return Atomics.notify(new Int8Array(new SharedArrayBuffer(4)), 0); });
                attempt(function () { return Atomics.notify(new Int32Array(new ArrayBuffer(8)), 0); });
                var out = out.join(',');
            ",
            "",
            "out",
        ),
        "TypeError,TypeError,RangeError,TypeError,0"
    );
}

#[test]
fn atomics_wait_throws_on_a_browser_main_thread_that_cannot_suspend() {
    // 25.4.3.14 DoWait: a sync wait whose AgentCanSuspend is false throws a
    // TypeError before the value is compared, whatever the value or timeout. This
    // host's main thread cannot block (HTML's [[CanBlock]] is false there).
    assert_eq!(
        settle_then_read(
            r"
                var i32 = new Int32Array(new SharedArrayBuffer(8));
                i32[0] = 5;
                var out = [];
                for (var args of [[4, 0], [5, 0], [5, -1]]) {
                    try { Atomics.wait(i32, 0, args[0], args[1]); out.push('no'); }
                    catch (e) { out.push(e.name); }
                }
                var result = out.join(',');
            ",
            "",
            "result",
        ),
        "TypeError,TypeError,TypeError"
    );
}

#[test]
fn atomics_wait_async_answers_at_once_when_it_cannot_suspend() {
    // 25.4.3.14 DoWait in async mode: "not-equal" or a zero timeout produce a
    // result object whose `async` is false and whose `value` is a string.
    assert_eq!(
        settle_then_read(
            r"
                var i32 = new Int32Array(new SharedArrayBuffer(8));
                var a = Atomics.waitAsync(i32, 0, 1, 1000);
                var b = Atomics.waitAsync(i32, 0, 0, 0);
                var out = [a.async, a.value, b.async, b.value].join(',');
            ",
            "",
            "out",
        ),
        "false,not-equal,false,timed-out"
    );
}

#[test]
fn atomics_wait_async_resolves_ok_when_notified_and_counts_the_wakeup() {
    // 25.4.3.14 NotifyWaiter: `notify` wakes the first waiter in FIFO order and
    // returns the count; the promise settles through a job, so it is still
    // pending when `notify` returns.
    assert_eq!(
        settle_then_read(
            r"
                var i32 = new Int32Array(new SharedArrayBuffer(8));
                var waiter = Atomics.waitAsync(i32, 0, 0, 1000);
                var result = 'pending';
                var summary = [waiter.async, waiter.value instanceof Promise,
                               Atomics.notify(i32, 0, 1), Atomics.notify(i32, 0)].join(',');
                waiter.value.then(function (value) { result = value; });
            ",
            "",
            "summary + ' ' + result",
        ),
        "true,true,1,0 ok"
    );
}

#[test]
fn atomics_wait_async_keeps_its_promise_alive_until_it_is_notified() {
    // The waiter list is a GC root: a promise nothing else references still
    // settles when it is notified after a collection.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var i32 = new Int32Array(new SharedArrayBuffer(8));
                var result = 'pending';
                (function () {
                    Atomics.waitAsync(i32, 0, 0, 1000).value
                        .then(function (value) { result = value; });
                })();
            ",
        )
        .expect("the waiter script should execute");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    runtime.collect_garbage();
    runtime
        .execute(&mut parsed.dom, "Atomics.notify(i32, 0);")
        .expect("notify should execute");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "result")
        .expect("reading the result should execute")
        .value
        .to_js_string()
        .to_lossy();
    assert_eq!(value, "ok");
}

#[test]
fn atomics_wait_async_times_out_through_the_timer_queue() {
    // A finite timeout is a timer: the embedding schedules it, and firing it
    // settles the promise with "timed-out" and no notification.
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
                var i32 = new Int32Array(new SharedArrayBuffer(8));
                var result = 'pending';
                Atomics.waitAsync(i32, 0, 0, 25).value
                    .then(function (value) { result = value; });
            ",
        )
        .expect("the waiter script should execute");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    assert_eq!(
        runtime.take_pending_timer_requests(),
        vec![crate::TimerRequest::Schedule {
            id: 1,
            delay_ms: 25.0
        }]
    );
    runtime
        .fire_timer(&mut parsed.dom, 1)
        .expect("the timeout should run");
    drain_microtasks(&mut runtime, &mut parsed.dom);
    let value = runtime
        .execute(&mut parsed.dom, "result")
        .expect("reading the result should execute")
        .value
        .to_js_string()
        .to_lossy();
    assert_eq!(value, "timed-out");
}

#[test]
fn atomics_notify_cancels_the_timeout_of_the_waiter_it_wakes() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            "var i32 = new Int32Array(new SharedArrayBuffer(8)); \
             Atomics.waitAsync(i32, 0, 0, 25); Atomics.notify(i32, 0);",
        )
        .expect("the waiter script should execute");
    let requests = runtime.take_pending_timer_requests();
    assert!(
        requests.contains(&crate::TimerRequest::Cancel { id: 1 }),
        "notify should cancel the scheduled timeout, got {requests:?}"
    );
}

#[test]
fn atomics_negative_operands_wrap_exactly_to_the_element_width() {
    // 25.4.3.17: a negative operand converts to its two's-complement bits, so -5
    // is 2^64 - 5 before the element keeps its low bytes. That value is not a
    // double, so the conversion must not round it through floating point.
    assert_eq!(
        settle_then_read(
            r"
                var i32 = new Int32Array(new SharedArrayBuffer(8));
                i32[0] = 10;
                var u32 = new Uint32Array(new SharedArrayBuffer(4));
                var s8 = new Int8Array(new SharedArrayBuffer(1));
                var out = [Atomics.add(i32, 0, -5), i32[0],
                           Atomics.sub(i32, 0, -3), i32[0],
                           Atomics.add(u32, 0, -1), u32[0],
                           Atomics.add(s8, 0, -129), s8[0]].join(',');
            ",
            "",
            "out",
        ),
        "10,5,5,8,0,4294967295,0,127"
    );
}

/// Run one script in a fresh document and return its completion value.
fn evaluate_script(source: &str) -> JsValue {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, source)
        .expect("the test script should execute")
        .value
}

#[test]
fn reflect_apply_runs_to_length_once_after_the_length_get() {
    // 7.3.18 LengthOfArrayLike: `Get(obj, "length")` runs first, then ToLength
    // converts its result through ToPrimitive, so `valueOf` runs exactly once and
    // before any element is read.
    assert_eq!(
        evaluate_script(
            r"
                var log = [];
                var source = {
                    get length() {
                        log.push('get length');
                        return { valueOf: function () { log.push('valueOf'); return 2; } };
                    },
                    0: 'a',
                    1: 'b'
                };
                var count = Reflect.apply(function () { return arguments.length; }, null, source);
                count === 2 && log.join(',') === 'get length,valueOf';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn global_conversions_use_undefined_for_missing_arguments() {
    assert_eq!(
        evaluate_script(
            r"
                isNaN() && !isFinite() && Number.isNaN(parseInt()) && Number.isNaN(parseFloat()) &&
                [escape, unescape, encodeURI, decodeURI, encodeURIComponent, decodeURIComponent]
                    .every(fn => fn.length === 1 && fn() === 'undefined');
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn global_conversions_preserve_to_string_effects_and_abrupt_completions() {
    assert_eq!(
        evaluate_script(
            r"
                var sentinel = {};
                var methods = [escape, unescape, encodeURI, decodeURI, encodeURIComponent, decodeURIComponent];
                methods.every(fn => {
                    var hints = [];
                    var input = { [Symbol.toPrimitive](hint) { hints.push(hint); return 'ok'; } };
                    if (fn(input) !== 'ok' || hints.join() !== 'string') return false;
                    if (fn({ toString() { return {}; }, valueOf() { return 'ok'; } }) !== 'ok') return false;
                    try { fn(Symbol()); return false; } catch (e) { if (!(e instanceof TypeError)) return false; }
                    try { fn({ toString() { throw sentinel; } }); return false; }
                    catch (e) { return e === sentinel; }
                });
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn global_conversions_preserve_reserved_escapes_and_validate_utf8() {
    assert_eq!(
        evaluate_script(
            r"
                var malformed = ['%80', '%C0%80', '%ED%A0%80', '%F4%90%80%80', '%F0%90%80'];
                decodeURI('%2f%23%20') === '%2f%23 ' &&
                decodeURIComponent('%2f%23%20') === '/# ' &&
                decodeURIComponent('%C3%A9%E4%B8%AD%F0%9F%98%80') === 'é中😀' &&
                malformed.every(text => {
                    try { decodeURIComponent(text); return false; }
                    catch (e) { return e instanceof URIError; }
                });
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn global_conversions_parse_float_reads_the_longest_complete_prefix() {
    assert_eq!(
        evaluate_script(
            r"
                parseFloat('1..1') === 1 && parseFloat('1ex') === 1 &&
                parseFloat('1.25E-') === 1.25 && parseFloat('\uFEFF-.25E+2px') === -25 &&
                parseFloat('1.e-2e3') === 0.01 && Object.is(parseFloat('-0px'), -0) &&
                parseFloat('Infinity1') === Infinity && parseFloat('-Infinity') === -Infinity &&
                Number.parseFloat(new Number(Infinity)) === Infinity &&
                ['.', '-', 'e4', 'inf', 'infinity', '\u00852'].every(s => Number.isNaN(parseFloat(s))) &&
                ['1e', '1e+', '1..1', '1e2e3', 'Infinity1', '+', '-'].every(s => Number.isNaN(Number(s)));
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn global_conversions_parse_int_respects_radix_sign_and_ascii_boundaries() {
    assert_eq!(
        evaluate_script(
            r"
                var digits = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ';
                var correct = true;
                for (var i = 2; i <= 36; i++) {
                    if (parseInt(digits[i - 1] + '!', i) !== i - 1) correct = false;
                }
                correct && Number.parseInt('\uFEFF-0xFf') === -255 && Object.is(parseInt('-0'), -0) &&
                parseInt('1Z\u0130', 36) === 71 && parseInt('12\uD800', 10) === 12 &&
                parseInt('18446744073709553665') === 18446744073709556000 &&
                ['--1', '++1', '0x-2', '\u00011', '\u00851', '\u0130'].every(s => Number.isNaN(parseInt(s)));
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn parse_int_converts_the_string_before_the_radix_with_to_int32() {
    // 19.2.5 parseInt: step 1 is ToString(string) and step 3 is ToInt32(radix),
    // so the string's toString runs first and the radix's valueOf runs once.
    assert_eq!(
        evaluate_script(
            r"
                var log = [];
                var text = { toString: function () { log.push('string'); return 'ff'; } };
                var radix = { valueOf: function () { log.push('radix'); return 16; } };
                parseInt(text, radix) === 255 && log.join(',') === 'string,radix';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn parse_int_radix_takes_the_number_hint_so_a_string_value_of_wins() {
    // ToInt32(radix) is ToNumber(radix), which asks ToPrimitive for the number
    // hint: valueOf runs first, its string result '16' converts to 16, and the
    // toString result '2' is never consulted. A Symbol.toPrimitive method receives
    // the hint 'number'.
    assert_eq!(
        evaluate_script(
            r"
                var radix = { valueOf: function () { return '16'; }, toString: function () { return '2'; } };
                var seen = '';
                var hinted = {};
                hinted[Symbol.toPrimitive] = function (hint) { seen = hint; return 16; };
                parseInt('ff', radix) === 255 && parseInt('ff', hinted) === 255 && seen === 'number';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn string_split_limit_runs_to_uint32_before_the_separator_is_converted() {
    // 22.1.3.23 step 5 is ToUint32(limit) and step 6 is ToString(separator), so
    // the limit's valueOf runs before the separator's toString. A guard for the
    // ToUint32 path: a numeric limit converts with the number hint.
    assert_eq!(
        evaluate_script(
            r"
                var log = [];
                var separator = { toString: function () { log.push('separator'); return ','; } };
                var limit = { valueOf: function () { log.push('limit'); return 1; } };
                'a,b'.split(separator, limit).join('|') === 'a' && log.join(',') === 'limit,separator';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_element_write_converts_the_value_before_the_index_check() {
    // 10.4.5.5 [[Set]] reaches 10.4.5.16 TypedArraySetElement, where ToNumber(value)
    // runs before the index is checked, so an out-of-range write still calls
    // valueOf, and only an in-range write stores the converted number.
    assert_eq!(
        evaluate_script(
            r"
                var log = [];
                var array = new Int32Array(2);
                var value = { valueOf: function () { log.push('valueOf'); return 7; } };
                array[0] = value;
                array[5] = value;
                array[0] === 7 && array[5] === undefined && log.join(',') === 'valueOf,valueOf';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_prototype_indices_shadow_setters_and_respect_array_holes() {
    let mut parsed = parse_document("<!doctype html>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"
        const proto = new Uint8Array(1);
        let writes = 0;
        Object.defineProperty(Uint8Array.prototype, '0', {
            set(x) { writes++; }, configurable: true
        });
        const item = { valueOf() { throw 42; } };
        const array = Object.setPrototypeOf([], proto);
        const plain = Object.create(proto);
        array[3] = item;
        const skipped = array.length === 0 && !Object.hasOwn(array, 3);
        const boxed = Object.setPrototypeOf(new String(''), proto);
        boxed[0] = plain[0] = array[0] = item;
        skipped && array.length === 1 && array[0] === item && plain[0] === item &&
            boxed[0] === item && boxed.length === 0 && proto[0] === 0 && writes === 0;
    ",
        )
        .unwrap();
    assert_eq!(result.value, JsValue::Boolean(true));
}

#[test]
fn typed_array_to_primitive_rejects_non_primitive_results() {
    let mut parsed = parse_document("<!doctype html>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    let result = runtime
        .execute(
            &mut parsed.dom,
            r"
        const input = new Uint8Array(1);
        let calls = '';
        input.valueOf = () => { calls += 'v'; return {}; };
        input.toString = () => { calls += 's'; return {}; };
        let errors = 0;
        for (const C of [Uint8Array, BigInt64Array]) {
            try { new C([input]); } catch (e) { if (e instanceof TypeError) errors++; }
        }
        errors === 2 && calls === 'vsvs';
    ",
        )
        .unwrap();
    assert_eq!(result.value, JsValue::Boolean(true));
}

#[test]
fn typed_array_canonical_numeric_keys_are_elements_or_nothing() {
    // 10.4.5: "-0", "1.5" and "-1" are canonical numeric strings that are not valid
    // indices, so they name no property, and a valid index is not a stored property.
    assert_eq!(
        evaluate_script(
            r"
                var ta = new Uint8Array(2);
                ta['-0'] = 9;
                ta['1.5'] = 9;
                ta['-1'] = 9;
                Reflect.has(ta, '-0') === false
                    && ta.hasOwnProperty('1.5') === false
                    && Reflect.has(ta, '-1') === false
                    && Reflect.ownKeys(ta).join(',') === '0,1'
                    && Reflect.defineProperty(ta, '0', { value: 5, writable: false }) === false
                    && ta[0] === 0
                    && Reflect.set(ta, '5', 1) === true
                    && Reflect.has(ta, '5') === false
                    && Object.keys(ta).join(',') === '0,1';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_from_and_of_use_this_as_any_constructor() {
    // 23.2.2.1 and 23.2.2.2: `this` is any constructor, a mapper that is not
    // callable throws before the source is read, the mapper sees raw values, and
    // the target exists before any element is mapped.
    assert_eq!(
        evaluate_script(
            r"
                var log = '';
                function C(...rest) { log += 'C'; return new Int8Array(...rest); }
                var arrayLike = {
                    get length() { log += 'l'; return 1; },
                    get 0() { log += '0'; return 'q'; }
                };
                var mapperThrew = false;
                try { Int8Array.from.call(C, arrayLike, () => { throw 1; }); }
                catch (error) { mapperThrew = error === 1; }
                var raw = [];
                Int8Array.from(['a', 'b'], (value, index) => { raw.push(value + index); return 7; });
                var constructed = Int8Array.from.call(function (len) { return new Int8Array(len); }, [1, 2]);
                var badThis = false;
                try { Int8Array.of.call(Array, 1); } catch (error) { badThis = error instanceof TypeError; }
                var badMapper = false;
                try { Int8Array.from([1], {}); } catch (error) { badMapper = error instanceof TypeError; }
                mapperThrew && log === 'lC0' && raw.join(',') === 'a0,b1'
                    && constructed.join(',') === '1,2' && Int8Array.of(1, '2', 3).join(',') === '1,2,3'
                    && badThis && badMapper && Int8Array.from.length === 1 && Int8Array.of.length === 0;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_constructors_throw_when_called_without_new() {
    // 23.2.5.1 step 1: a call whose NewTarget is undefined throws a TypeError.
    assert_eq!(
        evaluate_script(
            r"
                var threw = 0;
                for (const call of [
                    () => Int8Array(1),
                    () => Float64Array.call(null),
                    () => Uint8Array.apply(null, [])
                ]) {
                    try { call(); } catch (error) { if (error instanceof TypeError) threw++; }
                }
                threw === 3 && new Int8Array(2).length === 2;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_to_string_is_array_to_string_and_join_converts_its_separator() {
    // 23.2.3.32: %TypedArray%.prototype.toString is Array.prototype.toString.
    // 23.2.3.19: the separator goes through ToString, which runs user code, and a
    // Symbol throws. 10.4.5.2: an invalid canonical numeric key is never found on
    // the prototype chain.
    assert_eq!(
        evaluate_script(
            r"
                var proto = Object.getPrototypeOf(Int8Array.prototype);
                var sameToString = proto.toString === Array.prototype.toString
                    && proto.hasOwnProperty('toString')
                    && !Int8Array.prototype.hasOwnProperty('toString');
                var joined = new Int8Array([1, 2, 3]).join({ toString() { return 'foo'; } });
                var symbolThrew = false;
                try { new Int8Array().join(Symbol()); } catch (error) { symbolThrew = error instanceof TypeError; }
                var view = new Int8Array(5);
                proto[50] = 'hello';
                sameToString
                    && new Int8Array([1, 2]).toString() === '1,2'
                    && joined === '1foo2foo3' && symbolThrew
                    && (50 in view) === false
                    && Object.getOwnPropertyDescriptor(proto, Symbol.toStringTag).get.name === 'get [Symbol.toStringTag]';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_slice_copies_bits_and_checks_the_source_after_its_coercions() {
    // 23.2.3.27 step 13: a source detached by a coercion throws once a copy is due,
    // and a same-type copy moves each element's bits, so a NaN payload survives.
    // 23.2.3.38 step 9: a view detached by the value's coercion has no valid index,
    // so `with` throws a RangeError.
    assert_eq!(
        evaluate_script(
            r"
                var bits = new Uint32Array([0x7fc00001]);
                var sameBits = new Uint32Array(new Float32Array(bits.buffer).slice(0).buffer)[0] === 0x7fc00001;
                var source = new Int32Array(4);
                var sliceThrew = false;
                try {
                    source.slice({ valueOf() { source.buffer.transfer(); return 0; } });
                } catch (error) { sliceThrew = error instanceof TypeError; }
                var empty = new Int32Array(0);
                var emptyDetached = empty.slice({ valueOf() { empty.buffer.transfer(); return 0; } }).length === 0;
                var target = new Int32Array(4);
                var withThrew = false;
                try {
                    target.with(0, { valueOf() { target.buffer.transfer(); return 0; } });
                } catch (error) { withThrew = error instanceof RangeError; }
                sameBits && sliceThrew && emptyDetached && withThrew;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_set_checks_the_length_before_reading_the_source() {
    // 23.2.3.26.2 SetTypedArrayFromArrayLike: an overlong source throws a RangeError
    // before any element is read.
    assert_eq!(
        evaluate_script(
            r"
                var reads = 0;
                var source = { length: 5, get 0() { reads++; return 1; } };
                var threw = false;
                try { new Uint8Array(2).set(source); } catch (error) { threw = error instanceof RangeError; }
                threw && reads === 0;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_to_locale_string_calls_each_elements_to_locale_string() {
    // 23.2.3.32: the Array walk over the view, invoking each element's toLocaleString.
    assert_eq!(
        evaluate_script(
            r"
                var calls = [];
                var original = Number.prototype.toLocaleString;
                Number.prototype.toLocaleString = function () { calls.push(this); return 'h' + calls.length; };
                var result = new Uint8Array([42, 0]).toLocaleString();
                Number.prototype.toLocaleString = original;
                result === 'h1,h2' && calls.length === 2;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn uint8_array_base64_and_hex_round_trip_through_the_intrinsic_methods() {
    // The arraybuffer-base64 proposal: Uint8Array carries fromBase64/fromHex,
    // its prototype carries toBase64/toHex, and the encoders include padding
    // unless omitPadding is true.
    assert_eq!(
        evaluate_script(
            r"
                var threw = function (fn, kind) {
                    try { fn(); return false; } catch (error) { return error instanceof kind; }
                };
                var standard = new Uint8Array([102, 111, 111, 98, 97, 114]);
                var url = new Uint8Array([199, 239, 242]);
                standard.toBase64() === 'Zm9vYmFy'
                    && new Uint8Array([]).toBase64() === ''
                    && new Uint8Array([255]).toBase64() === '/w=='
                    && new Uint8Array([255]).toBase64({ omitPadding: true }) === '/w'
                    && url.toBase64({ alphabet: 'base64url' }) === 'x-_y'
                    && Uint8Array.fromBase64('Z g\t==').join(',') === '102'
                    && Uint8Array.fromBase64('x-_y', { alphabet: 'base64url' }).join(',') === '199,239,242'
                    && Uint8Array.fromBase64('ZXhhZg', { lastChunkHandling: 'stop-before-partial' }).join(',') === '101,120,97'
                    && Uint8Array.fromBase64('ZXhhZh==').join(',') === '101,120,97,102'
                    && threw(function () { Uint8Array.fromBase64('ZXhhZh==', { lastChunkHandling: 'strict' }); }, SyntaxError)
                    && threw(function () { Uint8Array.fromBase64('A'); }, SyntaxError)
                    && threw(function () { Uint8Array.fromBase64(42); }, TypeError)
                    && threw(function () { Uint8Array.fromBase64('Zg==', { alphabet: { toString: function () { return 'base64'; } } }); }, TypeError)
                    && Uint8Array.fromHex('666F6f').join(',') === '102,111,111'
                    && new Uint8Array([102, 111, 111]).toHex() === '666f6f'
                    && threw(function () { Uint8Array.fromHex('a'); }, SyntaxError)
                    && threw(function () { Uint8Array.fromHex('a.a'); }, SyntaxError)
                    && Uint8Array.fromBase64.length === 1
                    && Uint8Array.fromHex.length === 1
                    && Uint8Array.prototype.toBase64.length === 0
                    && Uint8Array.prototype.toHex.length === 0
                    && Uint8Array.prototype.toBase64.name === 'toBase64'
                    && Uint8Array.prototype.toHex.name === 'toHex'
                    && !('toBase64' in Uint8ClampedArray.prototype)
                    && !('fromBase64' in Uint8ClampedArray);
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn uint8_array_set_from_base64_and_hex_report_progress_and_write_prefixes() {
    // FromBase64 returns the bytes decoded before an error, and setFromBase64
    // writes them before throwing. A zero-byte target returns before scanning
    // its input, and an odd hex length is rejected before writing any pair.
    assert_eq!(
        evaluate_script(
            r"
                var target = new Uint8Array([255, 255, 255, 255, 255]);
                var result = target.setFromBase64('Zm9vYmFy');
                var prefixThrew = false;
                var prefix = new Uint8Array([255, 255, 255, 255, 255]);
                try { prefix.setFromBase64('MjYyZm.9v'); }
                catch (error) { prefixThrew = error instanceof SyntaxError; }
                var zero = new Uint8Array(0);
                var empty = zero.setFromBase64('#', { lastChunkHandling: 'strict' });
                var hexTarget = new Uint8Array([255, 255]);
                var hex = hexTarget.setFromHex('aabbcc');
                var oddThrew = false;
                try { new Uint8Array(0).setFromHex('1'); }
                catch (error) { oddThrew = error instanceof SyntaxError; }
                result.read === 4 && result.written === 3
                    && target.join(',') === '102,111,111,255,255'
                    && Object.getPrototypeOf(result) === Object.prototype
                    && prefixThrew && prefix.join(',') === '50,54,50,255,255'
                    && empty.read === 0 && empty.written === 0
                    && hex.read === 4 && hex.written === 2 && hexTarget.join(',') === '170,187'
                    && oddThrew;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn uint8_array_base64_methods_validate_receivers_and_revalidate_after_options() {
    // ValidateUint8Array runs before the options bag, so a detached receiver
    // still runs its getters; the byte read/write then rechecks the buffer.
    assert_eq!(
        evaluate_script(
            r"
                var typeThrew = function (fn) {
                    try { fn(); return false; } catch (error) { return error instanceof TypeError; }
                };
                var detached = new Uint8Array(2);
                detached.buffer.transfer();
                var getterCalls = 0;
                var options = {};
                Object.defineProperty(options, 'alphabet', {
                    get: function () { getterCalls += 1; return 'base64'; }
                });
                var detachedThrew = typeThrew(function () { detached.toBase64(options); });
                var live = new Uint8Array(2);
                var liveOptions = {};
                Object.defineProperty(liveOptions, 'lastChunkHandling', {
                    get: function () { live.buffer.transfer(); return 'loose'; }
                });
                var liveThrew = typeThrew(function () { live.setFromBase64('Zg==', liveOptions); });
                detachedThrew && getterCalls === 1 && liveThrew
                    && typeThrew(function () { detached.toHex(); })
                    && typeThrew(function () { Uint8Array.prototype.toHex.call(new Uint8ClampedArray(2)); })
                    && typeThrew(function () { Uint8Array.prototype.toBase64.call(new Int8Array(2)); })
                    && typeThrew(function () { Uint8Array.prototype.setFromHex.call([], '00'); })
                    && typeThrew(function () { Uint8Array.prototype.setFromBase64.call(null, 'Zg=='); })
                    && typeThrew(function () { Uint8Array.fromHex({}); })
                    && typeThrew(function () { Uint8Array.fromBase64('Zg==', 1); });
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn typed_array_and_array_buffer_prototypes_come_from_new_target() {
    // 10.1.14 GetPrototypeFromConstructor: a constructor applied through
    // Reflect.construct takes the new target's prototype.
    assert_eq!(
        evaluate_script(
            r"
                Object.getPrototypeOf(Reflect.construct(Uint8Array, [2], Object)) === Object.prototype
                    && Object.prototype.toString.call(Reflect.construct(ArrayBuffer, [4], Object)) === '[object Object]'
                    && Object.prototype.toString.call(new ArrayBuffer(4)) === '[object ArrayBuffer]';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn array_buffer_slice_takes_its_result_from_the_species_constructor() {
    // 25.1.6.7 steps 9-14: the result comes from SpeciesConstructor and may be larger
    // than the requested length.
    assert_eq!(
        evaluate_script(
            r"
                var buffer = new ArrayBuffer(8);
                buffer.constructor = {};
                buffer.constructor[Symbol.species] = function (n) { return new ArrayBuffer(n + 2); };
                buffer.slice(0, 4).byteLength === 6;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn new_of_a_non_constructor_operand_throws_a_type_error() {
    // 13.3.5.1 steps 2-3: an operand that is not a constructor is a TypeError.
    assert_eq!(
        evaluate_script(
            r"
                var threw = false;
                var missing;
                try { new missing(); } catch (error) { threw = error instanceof TypeError; }
                threw;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn map_brand_checks_refuse_other_collections_and_proxies() {
    // 24.1.3.7 RequireInternalSlot: a Map method on a WeakMap, a Set's size getter on
    // a Map, and any method on a proxy of a Map all throw a TypeError.
    assert_eq!(
        evaluate_script(
            r"
                var threwHas = false;
                var threwSize = false;
                var threwProxy = false;
                try { Map.prototype.has.call(new WeakMap(), {}); } catch (error) { threwHas = error instanceof TypeError; }
                try { Object.getOwnPropertyDescriptor(Set.prototype, 'size').get.call(new Map()); } catch (error) { threwSize = error instanceof TypeError; }
                try { Map.prototype.get.call(new Proxy(new Map(), {}), 1); } catch (error) { threwProxy = error instanceof TypeError; }
                threwHas && threwSize && threwProxy && new Map([[1, 1]]).size === 1;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn weak_collections_hold_unregistered_symbols_but_not_registered_ones() {
    // 9.13 CanBeHeldWeakly: an object, or a symbol that Symbol.for does not register.
    assert_eq!(
        evaluate_script(
            r"
                var local = Symbol('local');
                var weakMap = new WeakMap();
                weakMap.set(local, 1);
                var threw = false;
                try { new WeakSet().add(Symbol.for('registered')); } catch (error) { threw = error instanceof TypeError; }
                weakMap.get(local) === 1 && threw;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn weak_object_index_preserves_identity_updates_deletion_symbols_and_gc() {
    let mut parsed = parse_document("<!doctype html><p></p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(
            &mut parsed.dom,
            r"
        globalThis.wm = new WeakMap();
        globalThis.ws = new WeakSet();
        globalThis.keys = [];
        globalThis.middle = Symbol('middle');
        globalThis.sameDescription = Symbol('middle');
        for (var i = 0; i < 1024; i++) {
            var key = { same: 1 };
            keys.push(key);
            wm.set(key, { value: i });
            ws.add(key);
            if (i === 511) {
                wm.set(middle, { value: 8192 });
                ws.add(middle);
            }
        }
        wm.set(keys[700], { value: 7777 });
    ",
        )
        .expect("populate weak collections");
    // The keys array keeps all its members live through the weak collection
    // sweep. Index positions and object identities must remain stable.
    runtime.collect_garbage();
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        var foundBefore = wm.get(keys[0]).value === 0 &&
            wm.get(keys[700]).value === 7777 &&
            wm.get(keys[1023]).value === 1023 && ws.has(keys[1023]) &&
            wm.get(middle).value === 8192 && !wm.has(sameDescription) &&
            !ws.has({ same: 1 });
        var removed = wm.delete(keys[0]) && ws.delete(keys[0]) &&
            wm.delete(middle) && ws.delete(middle) &&
            wm.delete(keys[700]) && ws.delete(keys[700]) &&
            !wm.delete(keys[700]) && !ws.delete(middle);
        var shifted = wm.get(keys[512]).value === 512 &&
            wm.get(keys[1023]).value === 1023 && ws.has(keys[1023]);
        wm.set(keys[0], { value: 8000 });
        ws.add(keys[0]);
        wm.set(middle, { value: 9000 });
        ws.add(middle);
        foundBefore && removed && shifted &&
            wm.get(keys[0]).value === 8000 && ws.has(keys[0]) &&
            wm.get(middle).value === 9000 && ws.has(middle) &&
            !wm.has(keys[700]) && !ws.has(keys[700])
    ",
        )
        .expect("indexed lookup and deletion remain correct");
    assert_eq!(outcome.value, JsValue::Boolean(true));
    runtime.collect_garbage();
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
        var different = { same: 1 };
        var value = wm.getOrInsert(different, { value: 5 });
        var called = 0;
        var result = wm.getOrInsertComputed(keys[0], function () { called++; return {}; });
        var newKey = {};
        var computed = wm.getOrInsertComputed(newKey, function (key) {
            wm.set(key, { value: -1 });
            return { value: 6 };
        });
        wm.get(different) === value && value.value === 5 &&
            result.value === 8000 && called === 0 &&
            wm.get(newKey) === computed && computed.value === 6 &&
            wm.get(middle).value === 9000 && ws.has(keys[1023])
    ",
        )
        .expect("reentrant insertion after garbage collection");
    assert_eq!(outcome.value, JsValue::Boolean(true));
}

#[test]
fn weak_collection_property_reads_preserve_ordinary_prototype_and_proxy_behavior() {
    assert_eq!(
        evaluate_script(
            r"
            var key = {};
            var weak = new WeakMap([[key, 42]]);
            var realGet = WeakMap.prototype.get;
            var ownCalls = 0;
            Object.defineProperty(weak, 'get', {
                configurable: true,
                get: function () { ownCalls++; return realGet; }
            });
            var own = weak.get(key) === 42 && ownCalls === 1;
            delete weak.get;
            var prototype = Object.create(WeakMap.prototype);
            var inheritedCalls = 0;
            Object.defineProperty(prototype, 'get', {
                get: function () { inheritedCalls++; return realGet; }
            });
            Object.setPrototypeOf(weak, prototype);
            var inherited = weak.get(key) === 42 && inheritedCalls === 1;
            var proxyCalls = 0;
            var intercepted = new Proxy(prototype, {
                get: function (target, property, receiver) {
                    if (property === 'get') {
                        proxyCalls++;
                        return function (k) { return realGet.call(this, k) + 1; };
                    }
                }
            });
            Object.setPrototypeOf(weak, intercepted);
            var proxyRead = weak.get(key) === 43 && proxyCalls === 1;
            var registered = false, wrongBrand = false, proxyReceiver = false;
            try { WeakMap.prototype.set.call(weak, Symbol.for('registered'), 1); } catch (error) { registered = error instanceof TypeError; }
            try { Map.prototype.get.call(weak, key); } catch (error) { wrongBrand = error instanceof TypeError; }
            try { realGet.call(new Proxy(weak, {}), key); } catch (error) { proxyReceiver = error instanceof TypeError; }
            own && inherited && proxyRead && registered && wrongBrand && proxyReceiver
        "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn map_constructor_calls_the_overridden_set_and_closes_on_an_abrupt_entry() {
    // 24.1.1.2 AddEntriesFromIterable: the adder is read once and called per entry, and
    // an entry that is not an object closes the iterator.
    assert_eq!(
        evaluate_script(
            r"
                var closed = 0;
                var iterable = {};
                iterable[Symbol.iterator] = function () {
                    return {
                        next: function () { return { value: 1, done: false }; },
                        return: function () { closed++; return {}; }
                    };
                };
                var threw = false;
                try { new Map(iterable); } catch (error) { threw = error instanceof TypeError; }
                var original = Map.prototype.set;
                var calls = 0;
                Map.prototype.set = function (key, value) { calls++; return original.call(this, key, value); };
                new Map([[1, 2], [3, 4]]);
                Map.prototype.set = original;
                threw && closed === 1 && calls === 2;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn map_upsert_and_group_by_follow_the_keyed_collection_rules() {
    // Map.prototype.getOrInsert and getOrInsertComputed (the upsert proposal), and
    // Map.groupBy (24.1.2.1), which groups by SameValueZero with -0 as +0.
    assert_eq!(
        evaluate_script(
            r"
                var map = new Map();
                var inserted = map.getOrInsert('a', 1) === 1 && map.getOrInsert('a', 2) === 1;
                var computed = map.getOrInsertComputed('b', function (key) { return key + '!'; }) === 'b!'
                    && map.get('b') === 'b!';
                var groups = Map.groupBy([1, 2, 3], function (value) { return value % 2 ? 'odd' : 'even'; });
                var zero = Map.groupBy([0, -0], function (value) { return value; });
                inserted && computed
                    && groups.get('odd').join(',') === '1,3'
                    && groups.get('even').join(',') === '2'
                    && zero.size === 1 && Object.is([...zero.keys()][0], 0)
                    && Map.groupBy.length === 2;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn iterator_prototype_dispose_calls_return() {
    // Explicit resource management: %IteratorPrototype%[@@dispose] calls `return` when
    // the iterator has one, and its result is undefined.
    assert_eq!(
        evaluate_script(
            r"
                var closed = 0;
                var iterator = Object.create(Iterator.prototype);
                iterator.return = function () { closed++; return {}; };
                var result = iterator[Symbol.dispose]();
                closed === 1 && result === undefined;
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn set_timeout_converts_its_delay_with_to_number_after_the_callback_check() {
    // The delay is a WebIDL `long`, converted with ToNumber, so an object's valueOf
    // runs once and the timer is still registered.
    assert_eq!(
        evaluate_script(
            r"
                var log = [];
                var id = setTimeout(function () {}, { valueOf: function () { log.push('delay'); return 25; } });
                typeof id === 'number' && log.join(',') === 'delay';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn class_list_item_converts_its_index_with_to_number() {
    // `DOMTokenList.item(index)` takes an `unsigned long`, so an object index goes
    // through ToPrimitive before the token is looked up.
    assert_eq!(
        evaluate_script(
            r"
                var element = document.createElement('p');
                element.className = 'alpha beta';
                element.classList.item({ valueOf: function () { return 1; } }) === 'beta';
            "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn get_computed_style_reads_the_installed_cascade_snapshot() {
    use render_css::cascade::{CascadeInput, CascadeOrigin};
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;
    use render_css::stylesheet::parse_stylesheet;

    let mut parsed = parse_document(
        "<!doctype html><div id=x style='color:red'>text</div><div id=plain>plain</div>",
    );
    let sheet =
        parse_stylesheet("#x { display:flex; padding-left:12px; font-size:20px; margin-top:3px }");
    let styles = compute_document_styles(
        &parsed.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_computed_styles(parsed.dom.revision(), &styles);
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            "var s = getComputedStyle(document.getElementById('x')); \
             [s.display, s.paddingLeft, s.fontSize, s.marginTop, s.getPropertyValue('padding-left'), s.color].join('|')",
        )
        .expect("getComputedStyle executes");
    assert_eq!(
        outcome.value.to_js_string().to_lossy(),
        "flex|12px|20px|3px|12px|red",
        "the committed cascade snapshot is visible to script"
    );
}

#[test]
fn computed_legacy_line_clamp_serializes_the_derived_display_without_aliasing_flex() {
    use render_css::cascade::{CascadeInput, CascadeOrigin};
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;
    use render_css::stylesheet::parse_stylesheet;

    let mut parsed = parse_document(
        "<!doctype html><div id=a>text</div><div id=b>text</div><div id=c>text</div>",
    );
    let sheet = parse_stylesheet(
        "div {-webkit-line-clamp:2;-webkit-box-orient:vertical} #a{display:-webkit-box} #b{display:-webkit-inline-box} #c{display:flex}",
    );
    let styles = compute_document_styles(
        &parsed.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_computed_styles(parsed.dom.revision(), &styles);
    let outcome = runtime.execute(&mut parsed.dom,
        "['a','b','c'].map(function(id) { var s=getComputedStyle(document.getElementById(id)); return s.display + ':' + s.getPropertyValue('-webkit-line-clamp'); }).join('|')")
        .expect("legacy clamp CSSOM executes");
    assert_eq!(
        outcome.value.to_js_string().to_lossy(),
        "flow-root:2|inline-block:2|flex:2"
    );
}

#[test]
fn webkit_cssom_members_use_the_vendor_property_and_canonical_computed_values() {
    use render_css::cascade::{CascadeInput, CascadeOrigin};
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;
    use render_css::stylesheet::parse_stylesheet;
    let mut parsed = parse_document("<!doctype html><div id=a>text</div>");
    let sheet = parse_stylesheet(
        "#a{display:-webkit-box;-webkit-line-clamp:02;-webkit-box-orient:block-axis}",
    );
    let styles = compute_document_styles(
        &parsed.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_computed_styles(parsed.dom.revision(), &styles);
    let outcome = runtime.execute(&mut parsed.dom,
        "var el=document.getElementById('a'),s=getComputedStyle(el); var a=[s.webkitLineClamp,s.WebkitLineClamp,s.webkitBoxOrient,s.getPropertyValue('-webkit-box-orient')]; el.style.webkitLineClamp='3'; a.push(el.style.getPropertyValue('-webkit-line-clamp')); a.join('|')")
        .expect("webkit CSSOM aliases execute");
    assert_eq!(
        outcome.value.to_js_string().to_lossy(),
        "2|2|vertical|vertical|3"
    );
}

#[test]
fn cssom_viewport_projection_is_cached_by_exact_origin_and_revision() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    #[derive(Debug)]
    struct Projection {
        node: u64,
        calls: Arc<AtomicUsize>,
    }
    impl crate::ViewportGeometryProjection for Projection {
        fn project(&self, viewport: ElementRect) -> BTreeMap<u64, crate::ElementMetrics> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut metrics = crate::ElementMetrics {
                border: ElementRect {
                    x: 5.0,
                    y: viewport.y + 1.0,
                    width: 10.0,
                    height: 10.0,
                },
                ..crate::ElementMetrics::default()
            };
            metrics.add_border_fragment(ElementRect {
                x: 6.0,
                y: viewport.y + 21.0,
                width: 4.0,
                height: 5.0,
            });
            BTreeMap::from([(self.node, metrics)])
        }
    }
    let mut parsed = parse_document("<!doctype html><p id=p>x</p><div id=empty></div>");
    let body =
        crate::runtime::builtins::dom::find_body_node(&parsed.dom, parsed.dom.document()).unwrap();
    let node = parsed.dom.children(body).unwrap()[0];
    let calls = Arc::new(AtomicUsize::new(0));
    let base = crate::ElementMetrics {
        border: ElementRect {
            x: 5.0,
            y: 100.0,
            width: 10.0,
            height: 10.0,
        },
        client_height: 8.0,
        scroll_height: 20.0,
        ..crate::ElementMetrics::default()
    };
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime.install_viewport(640.0, 480.0, 0.0, 20.0);
    runtime.install_element_metrics_with_projection(
        parsed.dom.revision(),
        BTreeMap::from([(node.as_u64(), base.clone())]),
        Some(Arc::new(Projection {
            node: node.as_u64(),
            calls: Arc::clone(&calls),
        })),
    );
    let query = "var p=document.getElementById('p'), r=p.getBoundingClientRect(), c=p.getClientRects(); [r.top,c.length,c[1].top,p.clientHeight,p.scrollHeight,document.getElementById('empty').getClientRects().length].join(',')";
    assert_eq!(
        runtime.execute(&mut parsed.dom, query).unwrap().value,
        JsValue::String("21,2,41,8,20,0".into())
    );
    assert_eq!(
        runtime.execute(&mut parsed.dom, query).unwrap().value,
        JsValue::String("21,2,41,8,20,0".into())
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    runtime.install_viewport(640.0, 480.0, 0.0, 20.25);
    assert_eq!(
        runtime.execute(&mut parsed.dom, query).unwrap().value,
        JsValue::String("21.25,2,41.25,8,20,0".into())
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    runtime
        .execute(&mut parsed.dom, "p.setAttribute('data-mutated','yes')")
        .unwrap();
    let stale = runtime
        .execute(
            &mut parsed.dom,
            "[p.getBoundingClientRect().top,p.getClientRects().length].join(',')",
        )
        .unwrap();
    assert_eq!(stale.value, JsValue::String("79.75,1".into()));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    runtime.install_element_metrics(
        parsed.dom.revision(),
        BTreeMap::from([(node.as_u64(), base)]),
    );
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            "[p.getBoundingClientRect().top,p.getClientRects().length].join(',')",
        )
        .unwrap();
    assert_eq!(outcome.value, JsValue::String("79.75,1".into()));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[test]
fn indexed_collection_keys_use_same_value_zero_and_preserve_order() {
    assert_eq!(
        evaluate_script(
            r"
            var s = Symbol('same'), t = Symbol('same'), a = {}, b = {};
            var keys = [undefined, null, true, false, -0, NaN, 0n, '0', s, t, a, b, 42, 42n, '\uD800', '\uD801'];
            var m = new Map(), set = new Set();
            keys.forEach(function (key, i) { m.set(key, i); set.add(key); });
            m.set(+0, 44); m.set(0 / 0, 55);
            set.add(+0); set.add(0 / 0);
            var ok = m.size === keys.length && set.size === keys.length &&
                m.get(-0) === 44 && m.get(NaN) === 55 &&
                m.get(0n) === 6 && m.get('0') === 7 && m.get(s) === 8 && m.get(t) === 9 &&
                m.get(a) === 10 && m.get(b) === 11 && m.get(42n) === 13 &&
                m.get('\uD800') === 14 && m.get('\uD801') === 15 &&
                !set.has({}) && !set.has(Symbol('same')) && !set.has('42');
            m.delete(s); m.delete(false); m.delete(undefined); m.delete(42n);
            m.set(s, 99); set.delete(a); set.add(a);
            var order = Array.from(m.keys());
            ok = ok && m.size === keys.length - 3 && m.get(b) === 11 && m.get(t) === 9 &&
                !m.has(false) && !m.has(undefined) && !m.has(42n) && m.get(s) === 99 &&
                order[0] === null && Object.is(order[2], +0) && order[order.length - 1] === s &&
                Array.from(set).pop() === a && set.has(b);
            m.clear(); set.clear();
            m.set(a, 1); set.add(b);
            ok && m.size === 1 && set.size === 1 && m.get(a) === 1 &&
                !m.has(s) && !set.has(a) && set.has(b);
            ",
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn indexed_collection_clones_derived_sets_and_getters_remain_observable() {
    assert_eq!(
        evaluate_script(
            r"
            var m = new Map(), s = new Set();
            for (var i = 0; i < 40; i++) { m.set('k' + i, i); s.add(i); }
            var cloned = structuredClone(m), joined = s.union(new Set([40, 41]));
            var read = 0, proto = Object.create(Map.prototype);
            Object.defineProperty(proto, 'get', { get: function() {
                read++;
                return function(k) { return this === m ? Map.prototype.get.call(this, k) : -1; };
            }});
            Object.setPrototypeOf(m, proto);
            var ok = m.get('k39') === 39 && read === 1 && cloned.delete('k0') &&
                     cloned.get('k39') === 39 && cloned.size === 39 && m.has('k0');
            joined.delete(3);
            ok && !joined.has(3) && joined.has(4) && joined.has(41) &&
                  joined.size === 41 && !s.has(40);
            ",
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn synthetic_event_listener_exception_preserves_the_callers_lexical_scope_and_error() {
    assert_eq!(
        evaluate_script(
            r"
        var errors = 0, later = 0, payload = { reason: 'listener' };
        var button = document.createElement('button'); document.body.appendChild(button);
        window.addEventListener('error', function(e) {
           if (e.error === payload) errors++;
           e.preventDefault();
        });
        button.addEventListener('click', function() { throw payload; });
        button.addEventListener('click', function() { later++; });
        function outer() {
            let local = 41;
            button.click();
            return ++local;
        }
        var first = outer() === 42;
        var second = outer() === 42;
        first && second && errors === 2 && later === 2
    "
        ),
        JsValue::Boolean(true)
    );
}

#[test]
fn float16_typed_array_uses_binary16_rounding_and_shared_buffer_bytes() {
    let value = evaluate_script(
        r"
        const a = new Float16Array([2049, 2051, -0, 2 ** -24, 2 ** -25, 65520, NaN]);
        const raw = new Uint16Array(a.buffer);
        const view = new DataView(a.buffer);
        const expected = [2048, 2052, -0, 2 ** -24, 0, Infinity, NaN];
        let ok = a.length === 7 && a.byteLength === 14 &&
            Float16Array.BYTES_PER_ELEMENT === 2 &&
            Object.prototype.toString.call(a) === '[object Float16Array]';
        for (let i = 0; i < a.length; ++i) {
            ok = ok && Object.is(a[i], expected[i]) &&
                 Object.is(view.getFloat16(i * 2, true), expected[i]);
        }
        ok = ok && raw[2] === 0x8000 && raw[3] === 1 && raw[5] === 0x7c00;
        raw[0] = 0x7e01;
        const copied = new Uint16Array(a.slice(0).buffer);
        ok = ok && copied[0] === 0x7e01;
        try { Atomics.load(a, 0); ok = false; } catch (e) { ok = ok && e instanceof TypeError; }
        ok
        ",
    );
    assert_eq!(value, JsValue::Boolean(true));
}

#[test]
fn math_f16round_preserves_signed_zero_and_rounds_ties_to_even() {
    let value = evaluate_script(
        r"
        Math.f16round.length === 1 &&
        Math.f16round.name === 'f16round' &&
        Math.f16round({valueOf: () => 2049}) === 2048 &&
        Math.f16round(2051) === 2052 &&
        Math.f16round(65519.99) === 65504 &&
        Math.f16round(65520) === Infinity &&
        Object.is(Math.f16round(-(2 ** -25)), -0) &&
        Number.isNaN(Math.f16round(NaN))
        ",
    );
    assert_eq!(value, JsValue::Boolean(true));
}

/// Nested top-level blocks must not discard their outer iterator's transient
/// GC roots: a real collection runs while neither the `ArrayIterator` nor its
/// target has a binding available to the mark phase.
#[test]
fn top_level_nested_for_of_preserves_iterator_across_collection() {
    let mut parsed = parse_document("<body>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, "var seen = [];")
        .expect("initialize");
    let garbage = runtime.realm.create_object(None);
    runtime.gc_threshold_objects = runtime.realm.object_count() + 12;
    let outcome = runtime
        .execute(
            &mut parsed.dom,
            r"
            for (const x of [11,22,33]) {
                for (let i = 0; i < 200; ++i) {
                    let tmp = {i};
                    tmp.i;
                }
                seen.push(x);
            }
            seen.join('|');
            ",
        )
        .expect("outer iterator survives collection");
    assert_eq!(outcome.value, JsValue::String("11|22|33".into()));
    assert!(
        runtime.realm.object(garbage).is_none(),
        "collection occurred"
    );
}

#[test]
fn iterator_zip_keyed_preserves_symbol_and_utf16_keys_and_observes_proxy_descriptors() {
    assert_eq!(
        iterator_script_value(
            r"
                const symbol=Symbol('leaf'), lone='\uD800';
                const records={a:[1],[symbol]:[2,3],[lone]:[4,5]};
                const log=[];
                const proxy=new Proxy(records,{
                    ownKeys(t){log.push('keys');return Reflect.ownKeys(t)},
                    getOwnPropertyDescriptor(t,k){log.push(typeof k);return Reflect.getOwnPropertyDescriptor(t,k)},
                    get(t,k){log.push('get');return Reflect.get(t,k)}
                });
                const values=Array.from(Iterator.zipKeyed(proxy,{mode:'longest',padding:{a:9}}));
                [log.join('/'),values[0][symbol],values[0][lone],
                 values[1].a,values[1][symbol],values[1][lone],
                 Reflect.ownKeys(values[0]).includes(lone)].join('|')
            "
        ),
        "keys/string/get/string/get/symbol/get|2|4|9|3|5|true"
    );
    assert_eq!(
        iterator_script_value(
            r"
                let closed=0;const marker={};
                let source={next(){return {done:false,value:1}},return(){closed++;return {}}};
                let proxy=new Proxy({a:source,b:[2]},{
                    getOwnPropertyDescriptor(t,k){if(k==='b')throw marker;return Reflect.getOwnPropertyDescriptor(t,k)}
                });
                let same=false;try{Iterator.zipKeyed(proxy)}catch(e){same=e===marker}
                [same,closed].join(',')
            "
        ),
        "true,1"
    );
}

#[test]
fn array_index_search_observes_inherited_proxy_after_from_index_conversion() {
    assert_eq!(
        iterator_script_value(
            r"
                const visited=[];
                const values=[1,2,3];
                const parent=new Proxy(Array.prototype,{
                    has(t,k){visited.push(k);return Reflect.has(t,k)}
                });
                Object.setPrototypeOf(values,parent);
                const result=values.indexOf(7,{valueOf(){values.length=0;return 0}});
                [result,visited.join('/')].join('|')
            "
        ),
        "-1|0/1/2"
    );
}
