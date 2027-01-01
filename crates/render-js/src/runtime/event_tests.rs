//! DOM event dispatch: the capture / target / bubble path and the listener
//! options that govern it.

use crate::JsRuntime;
use render_html::parse_document;

fn run(source: &str) -> String {
    let mut dom = parse_document(
        "<!doctype html><html><body><div id=outer><div id=inner><button id=leaf>x</button></div></div></body></html>",
    )
    .dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            "var log = []; var outer = document.getElementById('outer'); \
             var inner = document.getElementById('inner'); var leaf = document.getElementById('leaf');",
        )
        .expect("setup");
    runtime
        .execute(&mut dom, source)
        .unwrap_or_else(|error| panic!("{source}\n=> {error}"));
    assert!(runtime.prelude_error().is_none());
    runtime
        .execute(&mut dom, "log.join(',')")
        .expect("log")
        .value
        .to_js_string()
        .to_lossy()
}

#[test]
fn capture_runs_outside_in_then_bubble_inside_out() {
    assert_eq!(
        run(
            "outer.addEventListener('x', function () { log.push('outer-capture'); }, true); \
             outer.addEventListener('x', function () { log.push('outer-bubble'); }); \
             inner.addEventListener('x', function () { log.push('inner-capture'); }, { capture: true }); \
             inner.addEventListener('x', function () { log.push('inner-bubble'); }); \
             leaf.addEventListener('x', function () { log.push('leaf'); }); \
             window.addEventListener('x', function () { log.push('window-bubble'); }); \
             window.addEventListener('x', function () { log.push('window-capture'); }, true); \
             leaf.dispatchEvent(new Event('x', { bubbles: true }));"
        ),
        "window-capture,outer-capture,inner-capture,leaf,inner-bubble,outer-bubble,window-bubble"
    );
}

#[test]
fn a_non_bubbling_event_only_captures_and_hits_the_target() {
    assert_eq!(
        run(
            "outer.addEventListener('x', function () { log.push('outer-capture'); }, true); \
             outer.addEventListener('x', function () { log.push('outer-bubble'); }); \
             leaf.addEventListener('x', function () { log.push('leaf'); }); \
             leaf.dispatchEvent(new Event('x'));"
        ),
        "outer-capture,leaf"
    );
}

#[test]
fn at_the_target_capturing_listeners_run_before_the_others() {
    assert_eq!(
        run(
            "leaf.addEventListener('x', function () { log.push('plain-1'); }); \
             leaf.addEventListener('x', function () { log.push('capture'); }, true); \
             leaf.addEventListener('x', function () { log.push('plain-2'); }); \
             leaf.dispatchEvent(new Event('x'));"
        ),
        "capture,plain-1,plain-2"
    );
}

#[test]
fn stop_propagation_ends_the_path_but_not_the_current_stop() {
    assert_eq!(
        run(
            "leaf.addEventListener('x', function (e) { log.push('leaf-1'); e.stopPropagation(); }); \
             leaf.addEventListener('x', function () { log.push('leaf-2'); }); \
             outer.addEventListener('x', function () { log.push('outer'); }); \
             leaf.dispatchEvent(new Event('x', { bubbles: true }));"
        ),
        "leaf-1,leaf-2"
    );
    assert_eq!(
        run(
            "outer.addEventListener('x', function (e) { log.push('outer-capture'); e.stopPropagation(); }, true); \
             leaf.addEventListener('x', function () { log.push('leaf'); }); \
             leaf.dispatchEvent(new Event('x', { bubbles: true }));"
        ),
        "outer-capture"
    );
}

#[test]
fn stop_immediate_propagation_also_skips_later_listeners_on_the_same_target() {
    assert_eq!(
        run(
            "leaf.addEventListener('x', function (e) { log.push('a'); e.stopImmediatePropagation(); }); \
             leaf.addEventListener('x', function () { log.push('b'); }); \
             leaf.onx = null; leaf.dispatchEvent(new Event('x', { bubbles: true }));"
        ),
        "a"
    );
}

#[test]
fn once_and_remove_event_listener() {
    assert_eq!(
        run(
            "var n = 0; leaf.addEventListener('x', function () { n++; }, { once: true }); \
             leaf.dispatchEvent(new Event('x')); leaf.dispatchEvent(new Event('x')); log.push(n);"
        ),
        "1"
    );
    assert_eq!(
        run("function handler() { log.push('ran'); } \
             leaf.addEventListener('x', handler); leaf.addEventListener('x', handler); \
             leaf.dispatchEvent(new Event('x')); \
             leaf.removeEventListener('x', handler, true); leaf.dispatchEvent(new Event('x')); \
             leaf.removeEventListener('x', handler); leaf.dispatchEvent(new Event('x'));"),
        "ran,ran"
    );
    assert_eq!(
        run("function second() { log.push('second'); } \
             leaf.addEventListener('x', function () { log.push('first'); leaf.removeEventListener('x', second); }); \
             leaf.addEventListener('x', second); leaf.dispatchEvent(new Event('x'));"),
        "first"
    );
}

#[test]
fn handle_event_objects_are_listeners() {
    assert_eq!(
        run(
            "var h = { handleEvent: function (e) { log.push(e.type + (this === h)); } }; \
             leaf.addEventListener('x', h); leaf.dispatchEvent(new Event('x'));"
        ),
        "xtrue"
    );
}

#[test]
fn event_properties_describe_the_dispatch() {
    assert_eq!(
        run("leaf.addEventListener('x', function (e) { \
               log.push(e.eventPhase, e.target === leaf, e.currentTarget === leaf, e.srcElement === leaf, \
                        e.composedPath().length, e.isTrusted, typeof e.timeStamp); }); \
             var ev = new Event('x', { bubbles: true }); leaf.dispatchEvent(ev); \
             log.push(ev.eventPhase, ev.currentTarget, ev.composedPath().length);"),
        "2,true,true,true,7,false,number,0,,0"
    );
    assert_eq!(
        run(
            "outer.addEventListener('x', function (e) { log.push(e.eventPhase, e.target === leaf, e.currentTarget === outer); }, true); \
             outer.addEventListener('x', function (e) { log.push(e.eventPhase); }); \
             leaf.dispatchEvent(new Event('x', { bubbles: true }));"
        ),
        "1,true,true,3"
    );
}

#[test]
fn prevent_default_and_passive_listeners() {
    assert_eq!(
        run(
            "leaf.addEventListener('x', function (e) { e.preventDefault(); }); \
             log.push(leaf.dispatchEvent(new Event('x', { cancelable: true })), \
                      leaf.dispatchEvent(new Event('x')));"
        ),
        "false,true"
    );
    assert_eq!(
        run(
            "leaf.addEventListener('y', function (e) { e.preventDefault(); log.push(e.defaultPrevented); }, { passive: true }); \
             log.push(leaf.dispatchEvent(new Event('y', { cancelable: true })));"
        ),
        "false,true"
    );
}

#[test]
fn a_throwing_listener_does_not_stop_the_others() {
    assert_eq!(
        run(
            "var reported = []; window.addEventListener('error', function (e) { reported.push(e.message); }); \
             leaf.addEventListener('x', function () { throw new Error('boom'); }); \
             leaf.addEventListener('x', function () { log.push('after'); }); \
             outer.addEventListener('x', function () { log.push('outer'); }); \
             leaf.dispatchEvent(new Event('x', { bubbles: true })); log.push(reported.length);"
        ),
        "after,outer,1"
    );
}

#[test]
fn on_handler_properties_run_with_the_bubble_listeners() {
    assert_eq!(
        run(
            "leaf.addEventListener('x', function () { log.push('listener'); }); \
             leaf.onx = function () { log.push('handler'); }; leaf.dispatchEvent(new Event('x'));"
        ),
        "listener,handler"
    );
}

#[test]
fn subclassed_events_carry_their_own_fields() {
    assert_eq!(
        run(
            "class Tick extends Event { constructor(n) { super('tick', { bubbles: true }); this.n = n; } } \
             outer.addEventListener('tick', function (e) { log.push(e instanceof Tick, e.n); }); \
             leaf.dispatchEvent(new Tick(3));"
        ),
        "true,3"
    );
}

fn eval_dom(source: &str) -> String {
    let mut dom = parse_document(
        "<!doctype html><html><head><title>t</title></head><body><div id=a>text<!--c--><svg id=s><circle/></svg><input id=i></div></body></html>",
    )
    .dom;
    let mut runtime = JsRuntime::new(&dom);
    let value = runtime
        .execute(&mut dom, source)
        .unwrap_or_else(|error| panic!("{source}\n=> {error}"))
        .value
        .to_js_string()
        .to_lossy();
    assert!(runtime.prelude_error().is_none());
    value
}

#[test]
fn nodes_inherit_from_their_real_interfaces() {
    assert_eq!(
        eval_dom(
            "var div = document.getElementById('a'); var text = div.firstChild; var comment = div.childNodes[1]; \
             var input = document.getElementById('i'); var svg = document.getElementById('s'); \
             [div instanceof HTMLDivElement, div instanceof HTMLElement, div instanceof Element, div instanceof Node, \
              div instanceof EventTarget, div instanceof Text, \
              text instanceof Text, text instanceof CharacterData, text instanceof Node, text instanceof Element, \
              comment instanceof Comment, comment instanceof CharacterData, comment instanceof Text, \
              input instanceof HTMLInputElement, input instanceof HTMLDivElement, \
              svg instanceof SVGElement, svg instanceof SVGSVGElement, svg instanceof HTMLElement, svg instanceof Element, \
              document instanceof Document, document instanceof Node, document instanceof Element, \
              document.createDocumentFragment() instanceof DocumentFragment].join()"
        ),
        "true,true,true,true,true,false,\
         true,true,true,false,\
         true,true,false,\
         true,false,\
         true,true,false,true,\
         true,true,false,\
         true"
    );
}

#[test]
fn interface_objects_have_names_constants_and_a_chain() {
    assert_eq!(
        eval_dom(
            "[Node.TEXT_NODE, Node.ELEMENT_NODE, Node.DOCUMENT_POSITION_CONTAINS, HTMLElement.name, \
              Object.getPrototypeOf(HTMLElement) === Element, Object.getPrototypeOf(Element) === Node, \
              Object.getPrototypeOf(HTMLDivElement.prototype) === HTMLElement.prototype, \
              Object.prototype.toString.call(document.getElementById('a')), \
              Object.prototype.toString.call(document.createTextNode('x')), \
              document.getElementById('a').constructor === HTMLDivElement, \
              HTMLVideoElement.prototype instanceof HTMLMediaElement].join()"
        ),
        "3,1,8,HTMLElement,true,true,true,[object HTMLDivElement],[object Text],true,true"
    );
}

#[test]
fn text_comment_and_fragment_are_constructible() {
    assert_eq!(
        eval_dom(
            "var t = new Text('hi'); var c = new Comment('note'); var f = new DocumentFragment(); \
             f.appendChild(t); document.body.appendChild(f); \
             [t instanceof Text, t.nodeType, t.data, c.nodeType, c.data, f.childNodes.length, \
              document.body.lastChild === t].join()"
        ),
        "true,3,hi,8,note,0,true"
    );
    assert_eq!(
        eval_dom("try { new Element(); } catch (e) { e instanceof TypeError }"),
        "true"
    );
    assert_eq!(
        eval_dom("try { Text('x'); } catch (e) { e instanceof TypeError }"),
        "true"
    );
}

#[test]
fn return_value_cancels_only_a_cancelable_event_and_true_is_a_no_op() {
    // DOM §2.2: `returnValue = false` sets the canceled flag on a cancelable
    // event; `returnValue = true` never clears it, and `defaultPrevented` is read-only.
    assert_eq!(
        run(
            "var plain = new Event('x'); plain.returnValue = false; log.push(plain.returnValue, plain.defaultPrevented);"
        ),
        "true,false"
    );
    assert_eq!(
        run(
            "var c = new Event('x', { cancelable: true }); c.returnValue = false; log.push(c.returnValue, c.defaultPrevented); c.returnValue = true; log.push(c.returnValue); c.defaultPrevented = false; log.push(c.defaultPrevented);"
        ),
        "false,true,false,true"
    );
}

#[test]
fn cancel_bubble_only_sets_and_clears_after_dispatch() {
    // DOM §2.2: the `cancelBubble` setter ignores `false`. The dispatch unsets
    // the stop-propagation flag when it ends, so the flag does not outlive it.
    assert_eq!(
        run(
            "var e = new Event('x'); e.cancelBubble = true; log.push(e.cancelBubble); e.cancelBubble = false; log.push(e.cancelBubble);"
        ),
        "true,true"
    );
    assert_eq!(
        run(
            "var ev = new Event('x', { bubbles: true }); leaf.addEventListener('x', function (e) { e.stopPropagation(); log.push('leaf'); }); leaf.dispatchEvent(ev); log.push(ev.cancelBubble);"
        ),
        "leaf,false"
    );
}

#[test]
fn prevent_default_during_dispatch_sets_the_canceled_flag_for_good() {
    assert_eq!(
        run(
            "var ev = new Event('x', { cancelable: true }); leaf.addEventListener('x', function (e) { e.preventDefault(); }); log.push(leaf.dispatchEvent(ev), ev.defaultPrevented, ev.returnValue);"
        ),
        "false,true,false"
    );
}

#[test]
fn init_event_reinitialises_the_flags_and_the_fields() {
    // DOM §2.2 initEvent: clears the canceled and stop-propagation flags and
    // sets type, bubbles and cancelable.
    assert_eq!(
        run(
            "var e = new Event('x', { cancelable: true }); e.preventDefault(); e.cancelBubble = true; e.initEvent('y', true, true); log.push(e.type, e.bubbles, e.cancelable, e.defaultPrevented, e.returnValue, e.cancelBubble);"
        ),
        "y,true,true,false,true,false"
    );
}

#[test]
fn touch_and_wheel_listeners_are_passive_by_default_on_the_document_and_body() {
    // DOM §2.10 "default passive value": touchstart, touchmove, wheel and
    // mousewheel listeners are passive on the document and its body unless
    // `passive` is given explicitly.
    assert_eq!(
        run(
            "document.addEventListener('wheel', function (e) { e.preventDefault(); log.push(e.defaultPrevented); }); \
             log.push(document.dispatchEvent(new Event('wheel', { cancelable: true })));"
        ),
        "false,true"
    );
    assert_eq!(
        run(
            "document.body.addEventListener('touchmove', function (e) { e.preventDefault(); }); \
             log.push(document.body.dispatchEvent(new Event('touchmove', { cancelable: true })));"
        ),
        "true"
    );
    // The default does not reach other nodes or other types, and an explicit
    // `passive: false` overrides it.
    assert_eq!(
        run(
            "leaf.addEventListener('touchstart', function (e) { e.preventDefault(); }); \
             document.addEventListener('touchend', function (e) { e.preventDefault(); }); \
             document.addEventListener('wheel', function (e) { e.preventDefault(); }, { passive: false }); \
             log.push(leaf.dispatchEvent(new Event('touchstart', { cancelable: true })), \
                      document.dispatchEvent(new Event('touchend', { cancelable: true })), \
                      document.dispatchEvent(new Event('wheel', { cancelable: true })));"
        ),
        "false,false,false"
    );
}

#[test]
fn create_event_makes_an_uninitialized_event_that_init_event_sets_up() {
    // DOM §4.5: `createEvent("Event")` has an empty type until `initEvent`.
    assert_eq!(
        eval_dom(
            "var e = document.createEvent('Event'); var before = [e.type, e.bubbles, e.cancelable].join('/'); \
             e.initEvent('foo', true, false); before + ';' + e.type + '/' + e.bubbles + '/' + e.cancelable"
        ),
        "/false/false;foo/true/false"
    );
}

#[test]
fn time_stamp_is_coarsened_to_a_hundred_microseconds() {
    // HR-Time §5.4: the clock is coarsened, so a timestamp is a whole number of
    // hundredths of a millisecond.
    assert_eq!(
        eval_dom(
            "var t = new Event('x').timeStamp; String(Math.abs(Math.round(t * 10) - t * 10) < 1e-6)"
        ),
        "true"
    );
}

/// Run `source` as a classic script that throws, then read the log the page's
/// `seen` array collected. The script's name is given as its `filename`.
fn uncaught_error_log(setup: &str, source: &str, filename: &str) -> String {
    let mut dom = parse_document("<!doctype html><html><body></body></html>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(&mut dom, &format!("var seen = []; {setup}"))
        .expect("setup");
    assert!(
        runtime
            .execute_with_filename(&mut dom, source, filename)
            .is_err(),
        "the script was meant to throw"
    );
    runtime
        .execute(&mut dom, "seen.join(';')")
        .expect("read the log")
        .value
        .to_js_string()
        .to_lossy()
}

#[test]
fn window_onerror_is_called_with_the_five_error_event_arguments() {
    // HTML 8.1.8.1: an ErrorEvent reaches `window.onerror` as (message, filename,
    // lineno, colno, error), and the filename is the script's own URL.
    assert_eq!(
        uncaught_error_log(
            "window.onerror = function (message, filename, lineno, colno, error) { \
             seen.push([arguments.length, typeof message, filename, \
             error instanceof Error, error.message].join('|')); };",
            "throw new Error('boom')",
            "http://web-platform.test/resources/helper.js",
        ),
        "5|string|http://web-platform.test/resources/helper.js|true|boom"
    );
}

#[test]
fn an_error_listener_gets_the_event_and_not_the_onerror_arguments() {
    // `addEventListener('error')` is an ordinary listener: one argument, the event.
    assert_eq!(
        uncaught_error_log(
            "window.addEventListener('error', function (event) { \
             seen.push([arguments.length, event.type, event.message].join('|')); });",
            "throw new Error('boom')",
            "http://web-platform.test/a.js",
        ),
        "1|error|boom"
    );
}

#[test]
fn window_onerror_runs_once_for_an_uncaught_error_and_not_as_a_plain_listener() {
    // The generic `on<type>` path must not also call `window.onerror` with the
    // event object: if it did, the log would hold a second entry.
    assert_eq!(
        uncaught_error_log(
            "window.onerror = function () { seen.push('onerror:' + arguments.length); };",
            "throw new Error('boom')",
            "http://web-platform.test/a.js",
        ),
        "onerror:5"
    );
}

#[test]
fn an_inline_script_reports_the_document_as_filename_and_the_name_does_not_linger() {
    // A script read from a URL names that URL only while it runs. The next script
    // that is not read from a URL reports the document, as an inline script does.
    let mut dom = parse_document("<!doctype html><html><body></body></html>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            "var seen = []; window.onerror = function (message, filename) { seen.push(filename); };",
        )
        .expect("setup");
    assert!(
        runtime
            .execute_with_filename(&mut dom, "throw new Error('named')", "http://x.test/n.js")
            .is_err()
    );
    assert!(
        runtime
            .execute(&mut dom, "throw new Error('inline')")
            .is_err()
    );
    let log = runtime
        .execute(&mut dom, "seen.join(';') + '#' + location.href")
        .expect("read the log")
        .value
        .to_js_string()
        .to_lossy();
    let (names, href) = log.split_once('#').expect("log separator");
    assert_eq!(names, format!("http://x.test/n.js;{href}"));
}

fn script_owner(dom: &render_dom::Dom, id: &str) -> render_dom::NodeId {
    dom.nodes()
        .find_map(|(node, _)| {
            (dom.attribute(node, "id").ok().flatten() == Some(id)).then_some(node)
        })
        .expect("fixture script")
}

fn script_result(runtime: &mut JsRuntime, dom: &mut render_dom::Dom, source: &str) -> String {
    runtime
        .execute(dom, source)
        .expect("fixture script")
        .value
        .to_js_string()
        .to_lossy()
}

#[test]
fn parser_body_onload_is_the_window_handler_in_registration_order() {
    let mut dom = parse_document(r#"<!doctype html><head><script id="before"></script></head>
        <body onload="log.push('content:'+(this===window)+':'+(event.currentTarget===window)+':'+(event.target===document)+':'+event.eventPhase+':'+event.type)">
        <script id="after"></script></body>"#).dom;
    let before = script_owner(&dom, "before");
    let after = script_owner(&dom, "after");
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute_parser_script(
            &mut dom,
            "var log=[]; window.addEventListener('load',function(){log.push('head')});document.addEventListener('load',function(){log.push('unexpected document listener')})",
            None,
            before,
        )
        .unwrap();
    runtime.execute_parser_script(&mut dom,
        "log.push(typeof window.onload + ':' + (document.body.onload === window.onload)); window.addEventListener('load',function(){log.push('after')})",
        None, after).unwrap();
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "log.join(',')"),
        "function:true,head,content:true:true:true:2:load,after"
    );
}

#[test]
fn body_onload_slot_replacement_removal_and_distinct_add_listener() {
    let mut dom = parse_document("<!doctype html><body onload=\"log.push('old')\"></body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    let result = script_result(
        &mut runtime,
        &mut dom,
        "var log=[]; var f=function(){log.push('f')}; document.body.onload=f; \
        window.addEventListener('load',f); window.removeEventListener('load',f); \
        window.addEventListener('load',function(){log.push('later')}); \
        window.onload===f",
    );
    assert_eq!(result, "true");
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "log.join(',')"),
        "f,later"
    );
    script_result(
        &mut runtime,
        &mut dom,
        "log=[]; onload=null; window.addEventListener('load',f); onload=f",
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "log.join(',')"),
        "later,f,f"
    );
}

#[test]
fn body_load_content_attributes_recompile_and_remove_without_escaping_function() {
    let mut dom = parse_document("<!doctype html><body></body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    script_result(
        &mut runtime,
        &mut dom,
        "var log=[]; var b=document.body; window.addEventListener('load',function(){log.push('one')}); \
         b.setAttribute('onload','}); window.escaped=true; (function(){'); \
         window.addEventListener('load',function(){log.push('three')}); \
         b.setAttribute('onload',\"log.push('two')\");",
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(
            &mut runtime,
            &mut dom,
            "log.join(',')+':'+String(window.escaped)"
        ),
        "one,two,three:undefined"
    );
    script_result(
        &mut runtime,
        &mut dom,
        "log=[]; b.removeAttribute('onload')",
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "log.join(',')"),
        "one,three"
    );
}

#[test]
fn native_load_on_script_free_page_and_document_open_clear_old_handler() {
    let mut dom = parse_document(
        "<!doctype html><body onload=\"document.body.setAttribute('data-loaded','yes')\"></body>",
    )
    .dom;
    let mut runtime = JsRuntime::new(&dom);
    let document = dom.document();
    runtime
        .dispatch_dom_event(&mut dom, document, "load", false, false, false, &[])
        .unwrap();
    assert_eq!(
        script_result(
            &mut runtime,
            &mut dom,
            "document.body.getAttribute('data-loaded')"
        ),
        "yes"
    );
    script_result(
        &mut runtime,
        &mut dom,
        "document.open(); document.write('<!doctype html><body id=newbody>new</body>'); document.close()",
    );
    assert_eq!(
        script_result(
            &mut runtime,
            &mut dom,
            "document.body.id + ':' + String(document.body.getAttribute('data-loaded')) + ':' + String(window.onload==null)"
        ),
        "newbody:null:true"
    );
}

#[test]
fn body_onload_is_ready_for_dom_content_loaded_and_open_does_not_reenter_old_markup() {
    let mut dom = parse_document(r#"<!doctype html><head><script id="head"></script></head>
        <body onload="document.open();document.write('<!doctype html><body id=new>new</body>');document.close();window.count=(window.count||0)+1"></body>"#).dom;
    let owner = script_owner(&dom, "head");
    let mut runtime = JsRuntime::new(&dom);
    runtime.execute_parser_script(&mut dom, "var seen=[];document.addEventListener('DOMContentLoaded',function(){seen.push(typeof window.onload)})", None, owner).unwrap();
    let document = dom.document();
    runtime
        .dispatch_dom_event(
            &mut dom,
            document,
            "DOMContentLoaded",
            true,
            false,
            false,
            &[],
        )
        .unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "seen.join()"),
        "function"
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(
            &mut runtime,
            &mut dom,
            "document.body.id+':'+window.count+':'+String(window.onload==null)"
        ),
        "new:1:true"
    );
}

#[test]
fn body_load_only_uses_null_namespace_attributes_and_active_window() {
    let mut dom = parse_document("<!doctype html><body></body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    script_result(
        &mut runtime,
        &mut dom,
        "var log=[]; window.onload=function(){log.push('window')}; \
         document.body.setAttributeNS('urn:custom', 'onload', \"log.push('wrong')\"); \
         document.body.setAttributeNS(null, 'ONLOAD', \"log.push('wrong')\");",
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "log.join()"),
        "window"
    );
    script_result(
        &mut runtime,
        &mut dom,
        "log=[]; var b=document.createElement('body'); b.setAttributeNS(null, 'onload', \"log.push('alternate')\");",
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "log.join()"),
        "alternate"
    );
    script_result(
        &mut runtime,
        &mut dom,
        "log=[]; b.removeAttributeNS(null, 'onload');",
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(script_result(&mut runtime, &mut dom, "log.join()"), "");
}

#[test]
fn global_var_onload_initialization_registers_before_subsequent_listener() {
    let mut dom = parse_document("<!doctype html><body></body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    script_result(
        &mut runtime,
        &mut dom,
        "var log=[]; window.addEventListener('load', function(){log.push('one')}); \
        var onload=function(){log.push('two')}; window.addEventListener('load',function(){log.push('three')});",
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "log.join()"),
        "one,two,three"
    );
}

#[test]
fn defer_in_head_sees_and_replaces_the_parsed_body_onload() {
    let mut dom = parse_document("<!doctype html><head><script id=d src='deferred.js' defer></script></head><body onload=\"log.push('old')\"></body>").dom;
    let owner = script_owner(&dom, "d");
    let mut runtime = JsRuntime::new(&dom);
    runtime.execute_parser_script(&mut dom,
        "var log=[typeof window.onload];window.onload=function(){log.push('replacement')};window.addEventListener('load',function(){log.push('after')});",
        Some("https://fixture.invalid/deferred.js"), owner).unwrap();
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "log.join()"),
        "function,replacement,after"
    );
}

#[test]
fn module_entry_sees_and_replaces_the_parsed_body_onload() {
    let mut dom = parse_document("<!doctype html><body onload=\"window.trace='old'\"></body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    let compiled=crate::CompiledScript::compile_module(
        "window.trace=typeof window.onload;window.onload=function(){window.trace+=',replacement'};window.addEventListener('load',function(){window.trace+=',after'})",
        &crate::RuntimeLimits::default()
    ).unwrap();
    runtime
        .declare_module("fixture", &compiled, std::collections::BTreeMap::new())
        .unwrap();
    runtime.evaluate_module(&mut dom, "fixture").unwrap();
    runtime.dispatch_page_load(&mut dom).unwrap();
    assert_eq!(
        script_result(&mut runtime, &mut dom, "window.trace"),
        "function,replacement,after"
    );
}

#[test]
fn real_checkbox_click_preactivates_before_capture_and_emits_trusted_events() {
    assert_eq!(
        run(r"
            var c = document.createElement('input'); c.type = 'checkbox'; inner.appendChild(c);
            for (var t of ['click','input','change']) {
                inner.addEventListener(t, function(e) {
                    log.push(e.type + ':' + c.checked + ':' + e.isTrusted + ':' + e.composed + ':' + e.cancelable);
                }, true);
            }
            c.click();
            log.push(c.checked, c.defaultChecked, c.hasAttribute('checked'));
        "),
        "click:true:false:true:true,input:true:true:true:false,change:true:true:false:false,true,false,false"
    );
}

#[test]
fn checkbox_cancel_and_nested_dispatch_restore_the_dispatch_specific_state() {
    assert_eq!(
        run(r"
            var c = document.createElement('input'); c.type = 'checkbox'; inner.appendChild(c);
            c.indeterminate = true;
            var depth = 0;
            c.addEventListener('click', function(e) {
                log.push('click:' + depth + ':' + c.checked + ':' + c.indeterminate);
                if (!depth) {
                    depth = 1;
                    c.click();
                    try { c.dispatchEvent(e); } catch (error) { log.push(error.name); }
                    c.dispatchEvent(new MouseEvent('click', {cancelable:true}));
                    log.push('restored:' + c.checked);
                    e.preventDefault();
                } else {
                    e.preventDefault();
                }
            });
            c.addEventListener('input', function() { log.push('input'); });
            c.addEventListener('change', function() { log.push('change'); });
            c.click();
            log.push(c.checked, c.indeterminate);
        "),
        "click:0:true:false,InvalidStateError,click:1:false:false,restored:true,false,true"
    );
}

#[test]
fn checkbox_dispatch_distinguishes_disabled_detached_and_generic_events() {
    assert_eq!(
        run(r"
            var c = document.createElement('input'); c.type = 'checkbox'; c.disabled = true;
            inner.appendChild(c);
            for (var t of ['click','input','change']) {
                c.addEventListener(t, function(e) { log.push(e.type + ':' + c.checked); });
            }
            c.click();
            c.dispatchEvent(new MouseEvent('click'));
            c.dispatchEvent(new Event('click'));
            c.remove(); c.disabled = false; c.click();
            log.push(c.checked);
        "),
        "click:true,input:true,change:true,click:true,click:false,false"
    );
}

#[test]
fn checkbox_brand_is_not_a_mutable_prototype() {
    assert_eq!(
        run(r"
            var c = document.createElement('input'); c.type = 'checkbox'; inner.appendChild(c);
            var fake = new Event('click');
            Object.setPrototypeOf(fake, MouseEvent.prototype);
            c.dispatchEvent(fake); log.push(c.checked);
            var real = new MouseEvent('click');
            Object.setPrototypeOf(real, Event.prototype);
            c.dispatchEvent(real); log.push(c.checked);
        "),
        "false,true"
    );
}

#[test]
fn signal_removes_registrations_before_abort_observers_and_skips_aborted_signals() {
    assert_eq!(
        run(r"
        var c = new AbortController(), bus = new EventTarget();
        var targets = [leaf, document, window, bus, new XMLHttpRequest(), new Audio()];
        function deliver() { targets.forEach(function(t) { t.dispatchEvent(new Event('tick')); }); }
        c.signal.addEventListener('abort', function(e) {
            log.push(e.target === c.signal, e.isTrusted, c.signal.reason);
            deliver();
            e.stopImmediatePropagation();
        });
        targets.forEach(function(t, i) {
            t.addEventListener('tick', function() { log.push(i); }, {signal:c.signal});
        });
        deliver();
        c.abort('done');
        c.abort('again');
        targets.forEach(function(t) {
            t.addEventListener('tick', function() { log.push('late'); }, {signal:c.signal});
        });
        deliver();
    "),
        "0,1,2,3,4,5,true,true,done"
    );
}

#[test]
fn abort_during_dispatch_and_remove_then_readd_use_registration_identity() {
    assert_eq!(
        run(r"
        var c = new AbortController(), d = new AbortController();
        function skip() { log.push('removed'); }
        function keep() { log.push('kept'); }
        function again() { log.push('again'); }
        leaf.addEventListener('x', function() {
            c.abort();
            leaf.removeEventListener('x', again);
            leaf.addEventListener('x', again);
        }, {once:true});
        leaf.addEventListener('x', skip, {signal:c.signal});
        leaf.addEventListener('x', again);
        leaf.addEventListener('x', keep, {signal:d.signal});
        leaf.addEventListener('x', keep, {signal:c.signal, once:true});
        leaf.dispatchEvent(new Event('x'));
        log.push('/');
        leaf.dispatchEvent(new Event('x'));
        d.abort();
        leaf.dispatchEvent(new Event('x'));
    "),
        "kept,/,kept,again,again"
    );
}

#[test]
fn signal_brand_getters_and_remove_options_follow_web_idl() {
    assert_eq!(
        run(r"
        var options = {
            get signal() { log.push('signal'); return undefined; },
            get passive() { log.push('passive'); return true; },
            get capture() { log.push('capture'); return true; },
            get once() { log.push('once'); return false; }
        };
        function hit(e) { log.push('hit'); e.returnValue = false; e.preventDefault(); }
        leaf.addEventListener('x', hit, options);
        log.push(leaf.dispatchEvent(new Event('x', {cancelable:true})));
        leaf.removeEventListener('x', hit, options);
        [null, {}, Object.create(AbortSignal.prototype)].forEach(function(value) {
            try { leaf.addEventListener('x', hit, {signal:value}); }
            catch (e) { log.push(e.name); }
        });
        try { leaf.addEventListener('x', hit, {get signal(){ throw 'getter'; }}); }
        catch (e) { log.push(e); }
        leaf.dispatchEvent(new Event('x'));
    "),
        "capture,once,passive,signal,hit,true,capture,TypeError,TypeError,TypeError,getter"
    );
}

#[test]
fn non_node_targets_share_capture_passive_and_dispatch_state() {
    assert_eq!(
        run(r"
        var bus = new EventTarget();
        [window, bus].forEach(function(t) {
            var event = new Event('x', {cancelable:true});
            t.addEventListener('x', function(e) {
                e.stopPropagation();
                e.preventDefault();
                e.returnValue = false;
                log.push(e.composedPath().length, this === t, e.target === t, e.eventPhase);
                try { t.dispatchEvent(e); } catch (error) { log.push(error.name); }
            }, {passive:true,once:true});
            t.addEventListener('x', function(e) { log.push('capture'); }, {capture:true,once:true});
            t.addEventListener('x', function(e) { log.push('next'); }, {once:true});
            log.push(t.dispatchEvent(event), event.eventPhase, event.currentTarget === null, event.cancelBubble);
        });
    "),
        "capture,1,true,true,2,InvalidStateError,next,true,0,true,false,capture,1,true,true,2,InvalidStateError,next,true,0,true,false"
    );
}

#[test]
fn initialized_empty_type_is_valid_but_uninitialized_and_fake_events_fail() {
    assert_eq!(
        run(r"
        leaf.addEventListener('', function(){ log.push('empty'); });
        var e = document.createEvent('Event');
        try { leaf.dispatchEvent(e); } catch (err) { log.push(err.name); }
        e.initEvent('');
        leaf.dispatchEvent(e);
        leaf.dispatchEvent(new Event(''));
        try { leaf.dispatchEvent({type:'x'}); } catch (err) { log.push(err.name); }
    "),
        "InvalidStateError,empty,empty,TypeError"
    );
}

#[test]
fn abort_signal_state_is_internal_and_survives_collection() {
    let mut dom = parse_document("<body></body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            r"
        var c = new AbortController(), target = new EventTarget(), log = [];
        target.addEventListener('x', function(){ log.push('run'); }, {signal:c.signal});
        c.signal.onabort = function(e) { log.push(e.type, e.target === this, this.reason.msg); };
        c.signal.aborted = true;
    ",
        )
        .unwrap();
    runtime.collect_garbage();
    runtime
        .execute(
            &mut dom,
            r"
        target.dispatchEvent(new Event('x'));
        c.abort({msg:'yes'});
        c.signal.aborted = false;
        c.signal.reason = 'no';
        c.abort('no');
    ",
        )
        .unwrap();
    runtime.collect_garbage();
    let result = runtime
        .execute(
            &mut dom,
            r"
        target.dispatchEvent(new Event('x'));
        log.push(c.signal.aborted, c.signal.reason.msg);
        log.join(',')
    ",
        )
        .unwrap();
    assert_eq!(
        result.value.to_js_string().to_lossy(),
        "run,abort,true,yes,true,yes"
    );
}

#[test]
fn native_click_event_survives_collection_while_constructing_dispatch_path() {
    let mut dom = parse_document("<body><div><button id=leaf>Click</button></div></body>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(
            &mut dom,
            r"
        'use strict';
        var leaf = document.getElementById('leaf'), log = [];
        leaf.addEventListener('click', function(e) {
            e.marker = 42;
            log.push(e instanceof PointerEvent, e.type, e.target === leaf,
                e.marker, e.isTrusted);
        });
    ",
        )
        .expect("setup");
    let node = runtime
        .value_as_node(&runtime.realm.global("leaf").expect("leaf"))
        .expect("button");
    let junk = runtime.realm.create_object(None);
    // Creating the Event succeeds. The immediately following target wrapper
    // capacity check crosses the threshold before the event path is rooted.
    runtime.gc_threshold_objects = runtime.realm.object_count() + 1;
    assert!(
        runtime
            .dispatch_dom_event(&mut dom, node, "click", true, true, true, &[])
            .expect("click")
    );
    assert!(
        runtime.realm.object(junk).is_none(),
        "GC ran inside dispatch"
    );
    assert_eq!(
        runtime
            .execute(&mut dom, "log.join(',')")
            .expect("log")
            .value
            .to_js_string()
            .to_lossy(),
        "true,click,true,42,true"
    );
}

#[test]
fn event_interface_constants_and_legacy_unforgeable_trusted_accessor() {
    assert_eq!(
        run(r"
            var e = new Event('x'), another = new Event('y');
            var good = true;
            ['NONE','CAPTURING_PHASE','AT_TARGET','BUBBLING_PHASE'].forEach(function(name,i){
                [Event, Event.prototype].forEach(function(owner){
                    var d=Object.getOwnPropertyDescriptor(owner,name);
                    good=good && !!d && d.value===i && d.enumerable && !d.writable && !d.configurable;
                });
            });
            var accessor=Object.getOwnPropertyDescriptor(e,'isTrusted');
            var second=Object.getOwnPropertyDescriptor(another,'isTrusted');
            var wrongReceiver=false;
            try { accessor.get.call({}); } catch(error) { wrongReceiver=error instanceof TypeError; }
            log.push(good, e.eventPhase===Event.NONE,
                typeof accessor.get==='function', accessor.get===second.get,
                accessor.get.name==='get isTrusted', accessor.get.length===0,
                accessor.set===undefined, accessor.enumerable, !accessor.configurable,
                !('value' in accessor), !('writable' in accessor),
                wrongReceiver, e.isTrusted===false,
                !Reflect.set(e,'isTrusted',true), !Reflect.deleteProperty(e,'isTrusted'),
                !Reflect.defineProperty(e,'isTrusted',{value:true}));
            leaf.dispatchEvent(e);
            e.initEvent('again',false,false);
            log.push(e.isTrusted===false, Object.getOwnPropertyDescriptor(e,'isTrusted').get===accessor.get);
        "),
        "true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true"
    );
}

#[test]
fn window_current_event_precedes_handle_event_lookup_and_restores_after_nested_dispatch() {
    assert_eq!(
        run(r"
            var d=Object.getOwnPropertyDescriptor(window,'event');
            var t=new EventTarget(), a=new Event('a'), b=new Event('b');
            log.push(typeof d.get==='function',typeof d.set==='function',d.enumerable,d.configurable,
                     window.event===undefined);
            t.addEventListener('b',function(){log.push(window.event===b);});
            t.addEventListener('a',{
                get handleEvent(){
                    log.push(window.event===a);
                    return function(){t.dispatchEvent(b);log.push(window.event===a);};
                }
            });
            t.dispatchEvent(a);
            log.push(window.event===undefined);
            window.event=7;
            log.push(window.event===7,Object.getOwnPropertyDescriptor(window,'event').value===7);
            delete window.event;
            log.push(window.event===undefined);
        "),
        "true,true,true,true,true,true,true,true,true,true,true,true"
    );
}

#[test]
fn window_current_event_belongs_to_listener_realm_not_event_target_realm() {
    assert_eq!(
        run(r"
            var frame=document.createElement('iframe');
            document.body.appendChild(frame);
            var other=frame.contentWindow;
            var t=new other.EventTarget(), e=new Event('x');
            t.addEventListener('x',function(ev){
                log.push(ev===e,window.event===e,other.event===undefined);
            });
            t.dispatchEvent(e);
            log.push(window.event===undefined,other.event===undefined);
        "),
        "true,true,true,true,true"
    );
}

#[test]
fn legacy_window_event_uses_original_shadow_membership_when_listener_moves_node() {
    assert_eq!(
        run(r"
            var host=document.createElement('div');
            document.body.appendChild(host);
            var shadow=host.attachShadow({mode:'open'});
            var child=document.createElement('button');
            shadow.appendChild(child);
            var ev=new Event('x',{bubbles:true,composed:true});
            child.addEventListener('x',function(){
                log.push(window.event===undefined);
                host.appendChild(child);
            });
            child.addEventListener('x',function(){log.push(window.event===undefined);});
            host.addEventListener('x',function(){log.push(window.event===ev);});
            child.dispatchEvent(ev);
            log.push(window.event===undefined);
        "),
        "true,true,true,true"
    );
}
