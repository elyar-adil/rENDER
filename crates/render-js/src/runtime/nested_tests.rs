//! Nested browsing contexts: iframes that display their own documents, their
//! `contentWindow` and `contentDocument`, `parent`, `top`, the `load` event of
//! an iframe, and `postMessage` between windows.

use std::collections::BTreeMap;

use crate::{DocumentLoader, JsRuntime, RuntimeLimits, TimerRequest};
use render_dom::Dom;
use render_html::parse_document;
use url::Url;

const PAGE_URL: &str = "http://example.test/page.html";

/// A loader over an in-memory table of documents, keyed by absolute URL.
#[derive(Debug)]
struct TableLoader(BTreeMap<String, String>);

impl DocumentLoader for TableLoader {
    fn load_text(&mut self, url: &Url) -> Option<String> {
        self.0.get(url.as_str()).cloned()
    }
}

/// A page from `html`, with `loader` as the host's documents.
fn page(html: &str, loader: BTreeMap<String, String>) -> (Dom, JsRuntime) {
    let mut dom = parse_document(html).dom;
    let url = Url::parse(PAGE_URL).expect("valid URL");
    let mut runtime = JsRuntime::with_limits_and_url(&dom, RuntimeLimits::default(), &url);
    runtime.set_document_loader(Box::new(TableLoader(loader)));
    // Any script run connects the page's iframes, so run an empty one.
    run(&mut dom, &mut runtime, "0");
    (dom, runtime)
}

fn run(dom: &mut Dom, runtime: &mut JsRuntime, source: &str) -> String {
    runtime
        .execute(dom, source)
        .map(|outcome| outcome.value.to_js_string().to_lossy())
        .unwrap_or_else(|error| panic!("{source}\n=> {error}"))
}

/// Runs queued microtasks and fires scheduled timers, which is how frame loads,
/// frame `load` events and messages make progress, until nothing is left.
fn settle(dom: &mut Dom, runtime: &mut JsRuntime) {
    for _ in 0..64 {
        let mut did_work = false;
        for microtask in runtime.take_pending_microtasks() {
            did_work = true;
            let _ = runtime.invoke_microtask(dom, microtask);
        }
        for request in runtime.take_pending_timer_requests() {
            if let TimerRequest::Schedule { id, .. } = request {
                did_work = true;
                let _ = runtime.fire_timer(dom, id);
            }
        }
        if !did_work {
            return;
        }
    }
    panic!("the event loop did not settle");
}

#[test]
fn each_realm_has_its_own_selection() {
    let html = "<body><iframe srcdoc=\"<p id=x>child text</p>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "var f = document.querySelector('iframe'); var w = f.contentWindow; \
             var s1 = getSelection(); var s2 = w.getSelection(); \
             var t = w.document.getElementById('x').firstChild; s2.selectAllChildren(t); \
             [s1 !== s2, s1.rangeCount, s1.type, s2.rangeCount, s2.toString(), \
              s2 instanceof w.Selection, s2 instanceof Selection, w.getSelection() === s2, \
              w.document.getSelection() === s2].join()"
        ),
        "true,0,None,1,child text,true,false,true,true"
    );
}

#[test]
fn an_inserted_iframe_has_its_own_window_and_document_at_once() {
    let (mut dom, mut runtime) = page("<body></body>", BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var f = document.createElement('iframe'); document.body.appendChild(f); var w = f.contentWindow;",
    );
    assert_eq!(run(&mut dom, &mut runtime, "w !== window"), "true");
    assert_eq!(
        run(&mut dom, &mut runtime, "w.document !== document"),
        "true"
    );
    assert_eq!(
        run(&mut dom, &mut runtime, "f.contentDocument === w.document"),
        "true"
    );
    assert_eq!(run(&mut dom, &mut runtime, "w.parent === window"), "true");
    assert_eq!(run(&mut dom, &mut runtime, "w.top === window"), "true");
    assert_eq!(run(&mut dom, &mut runtime, "w.frameElement === f"), "true");
    assert_eq!(
        run(&mut dom, &mut runtime, "window.frameElement === null"),
        "true"
    );
}

#[test]
fn a_srcdoc_script_runs_in_its_own_realm_and_sees_its_parent_and_top() {
    let html = "<body><iframe srcdoc=\"<script>var inner = 'child'; var seenParent = parent.marker; var seenTop = top.marker;</script>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    run(&mut dom, &mut runtime, "var marker = 'page';");
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "document.querySelector('iframe').contentWindow.inner"
        ),
        "child"
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "document.querySelector('iframe').contentWindow.seenParent"
        ),
        "page"
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "document.querySelector('iframe').contentWindow.seenTop"
        ),
        "page"
    );
    assert!(run(&mut dom, &mut runtime, "typeof inner").contains("undefined"));
}

#[test]
fn an_iframe_fires_load_after_its_document_scripts_ran() {
    let html = "<body><iframe srcdoc=\"<script>var ran = true;</script>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var order = []; var f = document.querySelector('iframe'); f.addEventListener('load', function () { order.push('frame-load:' + f.contentWindow.ran); });",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(&mut dom, &mut runtime, "order.join()"),
        "frame-load:true"
    );
}

#[test]
fn an_iframe_src_loads_through_the_document_loader_with_its_own_url() {
    let mut documents = BTreeMap::new();
    documents.insert(
        "http://example.test/frame.html".to_owned(),
        "<script>var loaded = 'from src';</script>".to_owned(),
    );
    let html = "<body><iframe src=\"frame.html\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, documents);
    settle(&mut dom, &mut runtime);
    let frame = "document.querySelector('iframe').contentWindow";
    assert_eq!(
        run(&mut dom, &mut runtime, &format!("{frame}.loaded")),
        "from src"
    );
    assert_eq!(
        run(&mut dom, &mut runtime, &format!("{frame}.location.href")),
        "http://example.test/frame.html"
    );
}

#[test]
fn an_iframe_whose_src_cannot_load_still_loads_an_empty_document() {
    let html = "<body><iframe src=\"missing.html\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var fired = 0; document.querySelector('iframe').addEventListener('load', function () { fired++; });",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "fired"), "1");
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "document.querySelector('iframe').contentDocument.body !== null"
        ),
        "true"
    );
}

#[test]
fn a_child_posts_a_message_that_reaches_the_parent_window_with_a_copy_of_its_data() {
    let html = "<body><iframe srcdoc=\"<script>var payload = {n: 7}; parent.postMessage(payload, '*');</script>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var got = null; var sameSource = null; window.addEventListener('message', function (e) { got = e.data; sameSource = e.source === document.querySelector('iframe').contentWindow; });",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "got.n"), "7");
    assert_eq!(run(&mut dom, &mut runtime, "sameSource"), "true");
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "got !== document.querySelector('iframe').contentWindow.payload"
        ),
        "true",
        "postMessage delivers a structured clone, not the sender's object"
    );
}

#[test]
fn a_message_to_a_different_origin_is_discarded() {
    let html = "<body><iframe srcdoc=\"<script>parent.postMessage('hello', 'https://elsewhere.test');</script>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var count = 0; window.addEventListener('message', function () { count++; });",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "count"), "0");
}

#[test]
fn a_window_listener_belongs_to_its_own_window() {
    let html = "<body><iframe srcdoc=\"<script>window.addEventListener('message', function () { window.childHeard = true; });</script>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var pageHeard = false; window.addEventListener('message', function () { pageHeard = true; }); window.postMessage('to the page', '*');",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "pageHeard"), "true");
    assert!(
        run(
            &mut dom,
            &mut runtime,
            "document.querySelector('iframe').contentWindow.childHeard"
        )
        .contains("undefined")
    );
}

#[test]
fn getelementbyid_searches_the_document_it_is_called_on() {
    let html =
        "<body><p id=\"shared\">page</p><iframe srcdoc=\"<p id=inner>child</p>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    settle(&mut dom, &mut runtime);
    let child = "document.querySelector('iframe').contentDocument";
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            &format!("{child}.getElementById('inner').textContent")
        ),
        "child"
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            &format!("{child}.getElementById('shared')")
        ),
        "null"
    );
    assert_eq!(
        run(&mut dom, &mut runtime, "document.getElementById('inner')"),
        "null"
    );
}

#[test]
fn a_node_of_a_frame_document_has_the_frame_realms_prototype() {
    let html = "<body><iframe srcdoc=\"<p id=inner>child</p>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    settle(&mut dom, &mut runtime);
    let body = "document.querySelector('iframe').contentDocument.body";
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            &format!(
                "{body} instanceof document.querySelector('iframe').contentWindow.HTMLElement"
            )
        ),
        "true"
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            &format!("{body} instanceof HTMLElement")
        ),
        "false"
    );
}

#[test]
fn removing_an_iframe_drops_its_browsing_context() {
    let html = "<body><iframe srcdoc=\"<p>x</p>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    settle(&mut dom, &mut runtime);
    run(
        &mut dom,
        &mut runtime,
        "var f = document.querySelector('iframe'); var kept = f.contentWindow; f.parentNode.removeChild(f);",
    );
    assert_eq!(run(&mut dom, &mut runtime, "f.contentWindow"), "null");
    assert_eq!(run(&mut dom, &mut runtime, "kept !== null"), "true");
}

#[test]
fn a_frame_that_cannot_get_a_realm_is_refused_and_the_page_keeps_running() {
    // With room for two realms, the third frame has no window, and nothing panics.
    // The self-hosted preludes consume heap objects too; 7000 still admits
    // exactly two nested realms at this engine revision.
    let mut dom = parse_document("<body></body>").dom;
    let url = Url::parse(PAGE_URL).expect("valid URL");
    let limits = RuntimeLimits {
        max_heap_objects: 7000,
        ..RuntimeLimits::default()
    };
    let mut runtime = JsRuntime::with_limits_and_url(&dom, limits, &url);
    run(
        &mut dom,
        &mut runtime,
        "for (var i = 0; i < 3; i++) { var f = document.createElement('iframe'); f.setAttribute('srcdoc', '<p>x</p>'); document.body.appendChild(f); }",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "var frames = document.querySelectorAll('iframe'); [0, 1, 2].map(function (i) { return frames[i].contentWindow === null; }).join()"
        ),
        "false,false,true"
    );
    assert_eq!(run(&mut dom, &mut runtime, "1 + 1"), "2");
}

#[test]
fn an_about_blank_frame_takes_its_creators_origin_so_same_origin_messages_reach_it() {
    let (mut dom, mut runtime) = page("<body></body>", BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var f = document.createElement('iframe'); document.body.appendChild(f); var w = f.contentWindow; var got = 'none'; w.addEventListener('message', function (e) { got = e.origin; }); w.postMessage('x', '/');",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "got"), "http://example.test");
}

#[test]
fn a_frame_without_src_keeps_the_window_script_set_up_before_its_load_task() {
    let (mut dom, mut runtime) = page("<body></body>", BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var f = document.createElement('iframe'); document.body.appendChild(f); f.contentWindow.kept = 'yes';",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "document.querySelector('iframe').contentWindow.kept"
        ),
        "yes"
    );
}

#[test]
fn a_srcdoc_script_resolves_its_src_against_the_embedding_document() {
    let mut documents = BTreeMap::new();
    documents.insert(
        "http://example.test/lib/helper.js".to_owned(),
        "var helped = 'yes';".to_owned(),
    );
    let html = "<body><iframe srcdoc=\"<script src='lib/helper.js'></script>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, documents);
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "document.querySelector('iframe').contentWindow.helped"
        ),
        "yes"
    );
}

#[test]
fn an_unparseable_target_origin_throws_a_syntax_error() {
    let (mut dom, mut runtime) = page("<body></body>", BTreeMap::new());
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "var name = 'none'; try { window.postMessage('x', 'http://[bad'); } catch (e) { name = e.name; } name"
        ),
        "SyntaxError"
    );
}

#[test]
fn the_page_load_event_reaches_the_window_once_when_the_embedder_dispatches_it() {
    let (mut dom, mut runtime) = page("<body></body>", BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var loads = 0; window.addEventListener('load', function () { loads++; });",
    );
    assert_eq!(
        run(&mut dom, &mut runtime, "loads"),
        "0",
        "nothing fires it by itself"
    );
    runtime
        .dispatch_page_load(&mut dom)
        .expect("the page's load event dispatches");
    assert_eq!(run(&mut dom, &mut runtime, "loads"), "1");
}

#[test]
fn a_node_made_by_a_frame_constructor_belongs_to_the_frame_document() {
    let (mut dom, mut runtime) = page("<body></body>", BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        "var f = document.createElement('iframe'); document.body.appendChild(f); var w = f.contentWindow;",
    );
    assert_eq!(
        run(&mut dom, &mut runtime, "new w.Text('x') instanceof w.Text"),
        "true"
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "new w.Text('x').ownerDocument === w.document"
        ),
        "true"
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "new Text('x').ownerDocument === document"
        ),
        "true"
    );
}

#[test]
fn a_srcdoc_body_onload_runs_in_its_own_window_and_parser_order() {
    let (mut dom, mut runtime) = page("<body></body>", BTreeMap::new());
    run(
        &mut dom,
        &mut runtime,
        r#"var f=document.createElement('iframe');
        f.setAttribute('srcdoc', '<!doctype html><head><script>var trace=[];window.addEventListener("load",function(){trace.push("head")})</script></head><body onload="trace.push(this===window ? \'body\' : \'wrong\')"><script>window.addEventListener("load",function(){trace.push("after")})</script></body>');
        document.body.appendChild(f);"#,
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(&mut dom, &mut runtime, "f.contentWindow.trace.join(',')"),
        "head,body,after"
    );
}

fn network_page(html: &str, allowed: bool) -> (Dom, JsRuntime) {
    let dom = parse_document(html).dom;
    let mut runtime = JsRuntime::with_limits_and_url(
        &dom,
        RuntimeLimits::default(),
        &Url::parse(PAGE_URL).unwrap(),
    );
    runtime.set_nested_network_allowed(allowed);
    (dom, runtime)
}

fn resource(content_type: &str, body: &str) -> crate::FetchOutcome {
    crate::FetchOutcome {
        status: 200,
        status_text: "OK".into(),
        headers: vec![("Content-Type".into(), content_type.into())],
        body: body.as_bytes().to_vec(),
    }
}

#[test]
fn network_frame_and_external_scripts_are_asynchronous_ordered_and_delay_load() {
    let (mut dom, mut runtime) = network_page("<iframe src='child/frame.html'></iframe>", true);
    run(
        &mut dom,
        &mut runtime,
        "var order=[]; var f=document.querySelector('iframe'); f.addEventListener('load',()=>order.push('frame')); addEventListener('load',()=>order.push('parent'));",
    );
    let document = dom.document();
    runtime
        .dispatch_dom_event(&mut dom, document, "load", false, false, false, &[])
        .unwrap();
    settle(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "order.join()"), "");
    let requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "http://example.test/child/frame.html");
    assert!(runtime.is_pending_nested_fetch(requests[0].id));
    let html = "<script>parent.order.push('inline-start');</script><script src='a.js'></script><script>parent.order.push('inline-mid');</script><script src='b.js'></script><script>addEventListener('load',()=>parent.order.push('child'));</script>";
    runtime.settle_fetch(
        &mut dom,
        requests[0].id,
        Ok(resource("text/html; charset=UTF-8", html)),
    );
    settle(&mut dom, &mut runtime);
    let scripts = runtime.take_pending_fetch_requests();
    assert_eq!(
        scripts
            .iter()
            .map(|request| request.url.as_str())
            .collect::<Vec<_>>(),
        [
            "http://example.test/child/a.js",
            "http://example.test/child/b.js"
        ]
    );
    assert_eq!(run(&mut dom, &mut runtime, "order.join()"), "inline-start");
    runtime.settle_fetch(
        &mut dom,
        scripts[1].id,
        Ok(resource("text/javascript", "parent.order.push('b')")),
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "order.join()"), "inline-start");
    runtime.settle_fetch(
        &mut dom,
        scripts[0].id,
        Ok(resource("application/javascript", "parent.order.push('a')")),
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(&mut dom, &mut runtime, "order.join()"),
        "inline-start,a,inline-mid,b,child,frame,parent"
    );
    assert_eq!(runtime.take_pending_fetch_requests(), []);
    assert_eq!(
        run(&mut dom, &mut runtime, "f.contentWindow.location.href"),
        "http://example.test/child/frame.html"
    );
}

#[test]
fn stale_frame_completions_do_not_cross_navigation_generations() {
    let (mut dom, mut runtime) = network_page("<iframe src='a.html'></iframe>", true);
    run(
        &mut dom,
        &mut runtime,
        "var f=document.querySelector('iframe'); var loads=0; f.addEventListener('load',()=>loads++);",
    );
    settle(&mut dom, &mut runtime);
    let old = runtime.take_pending_fetch_requests().pop().unwrap();
    run(&mut dom, &mut runtime, "f.setAttribute('src','b.html')");
    settle(&mut dom, &mut runtime);
    let middle = runtime.take_pending_fetch_requests().pop().unwrap();
    run(&mut dom, &mut runtime, "f.setAttribute('src','a.html')");
    settle(&mut dom, &mut runtime);
    let new = runtime.take_pending_fetch_requests().pop().unwrap();
    assert_ne!(old.id, new.id);
    runtime.settle_fetch(
        &mut dom,
        old.id,
        Ok(resource("text/html", "<script>parent.stale=1;</script>")),
    );
    runtime.settle_fetch(
        &mut dom,
        middle.id,
        Ok(resource("text/html", "<script>parent.stale=2;</script>")),
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(&mut dom, &mut runtime, "[typeof stale,loads].join()"),
        "undefined,0"
    );
    runtime.settle_fetch(
        &mut dom,
        new.id,
        Ok(resource("text/html", "<script>parent.fresh=3;</script>")),
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(&mut dom, &mut runtime, "[typeof stale,fresh,loads].join()"),
        "undefined,3,1"
    );
}

#[test]
fn restricted_frame_network_and_foreign_documents_fail_closed() {
    for (html, allowed) in [
        ("<iframe src='https://other.test/secret'></iframe>", true),
        ("<iframe sandbox src='denied.html'></iframe>", true),
        ("<iframe src='denied.html'></iframe>", false),
        (
            "<meta http-equiv='Content-Security-Policy' content=\"frame-src 'none'\"><iframe src='denied.html'></iframe>",
            true,
        ),
    ] {
        let (mut dom, mut runtime) = network_page(html, allowed);
        runtime.dispatch_page_load(&mut dom).unwrap();
        settle(&mut dom, &mut runtime);
        assert!(runtime.take_pending_fetch_requests().is_empty(), "{html}");
        assert_eq!(
            run(
                &mut dom,
                &mut runtime,
                "document.querySelector('iframe').contentDocument===null"
            ),
            "true",
            "{html}"
        );
    }
    for (name, value) in [
        ("X-Frame-Options", "DENY"),
        ("Content-Security-Policy", "frame-ancestors 'none'"),
    ] {
        let (mut dom, mut runtime) = network_page("<iframe src='child.html'></iframe>", true);
        runtime.dispatch_page_load(&mut dom).unwrap();
        settle(&mut dom, &mut runtime);
        let req = runtime.take_pending_fetch_requests().pop().unwrap();
        let mut response = resource("text/html", "<script>parent.secret=true;</script>");
        response.headers.push((name.into(), value.into()));
        runtime.settle_fetch(&mut dom, req.id, Ok(response));
        settle(&mut dom, &mut runtime);
        assert_eq!(
            run(
                &mut dom,
                &mut runtime,
                "[typeof secret,document.querySelector('iframe').contentDocument===null].join()"
            ),
            "undefined,true"
        );
    }
}

#[test]
fn a_document_without_scripts_still_loads_its_connected_network_frame() {
    let (mut dom, mut runtime) = network_page("<iframe src='child.html'></iframe>", true);
    runtime.dispatch_page_load(&mut dom).unwrap();
    settle(&mut dom, &mut runtime);
    let requests = runtime.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    runtime.settle_fetch(
        &mut dom,
        requests[0].id,
        Ok(resource("text/html", "<p id=child>loaded</p>")),
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "document.querySelector('iframe').contentDocument.getElementById('child').textContent"
        ),
        "loaded"
    );
}

#[test]
fn network_frame_script_execution_errors_and_resource_errors_dispatch_separately() {
    let (mut dom, mut runtime) = network_page("<iframe src='child.html'></iframe>", true);
    assert!(runtime.take_nested_script_audit().is_none());
    runtime.set_nested_script_audit(true);
    run(
        &mut dom,
        &mut runtime,
        "var log=[]; document.querySelector('iframe').addEventListener('load',()=>log.push('frame')); addEventListener('load',()=>log.push('parent'));",
    );
    runtime.dispatch_page_load(&mut dom).unwrap();
    settle(&mut dom, &mut runtime);
    let frame = runtime.take_pending_fetch_requests().pop().unwrap();
    let html = r#"<script>addEventListener('error',e=>parent.log.push('window:'+e.error.name));parent.log.push('inline');</script><script src='ok.js' onload="parent.log.push('ok-load')" onerror="parent.log.push('ok-error')"></script><script src='syntax.js' onload="parent.log.push('syntax-load')" onerror="parent.log.push('syntax-error')"></script><script src='runtime.js' onload="parent.log.push('runtime-load')" onerror="parent.log.push('runtime-error')"></script><script src='missing.js' onload="parent.log.push('missing-load')" onerror="parent.log.push('missing-error')"></script><script>addEventListener('load',()=>parent.log.push('child'));</script>"#;
    runtime.settle_fetch(&mut dom, frame.id, Ok(resource("text/html", html)));
    settle(&mut dom, &mut runtime);
    let reqs = runtime.take_pending_fetch_requests();
    assert_eq!(reqs.len(), 4);
    for (req, result) in reqs.iter().zip([
        Ok(resource("text/javascript", "parent.log.push('ok');")),
        Ok(resource("text/javascript", "let = ;")),
        Ok(resource("text/javascript", "throw new TypeError('oops');")),
        Err("network failed".into()),
    ]) {
        runtime.settle_fetch(&mut dom, req.id, result);
    }
    settle(&mut dom, &mut runtime);
    // Independent Chrome159 oracle: a successful script transfer still fires
    // its load event when compilation/evaluation reports a window error.
    assert_eq!(
        run(&mut dom, &mut runtime, "log.join()"),
        "inline,ok,ok-load,window:SyntaxError,syntax-load,window:TypeError,runtime-load,missing-error,child,frame,parent"
    );
    let audit = runtime
        .take_nested_script_audit()
        .expect("explicit host audit");
    assert!(!audit.truncated);
    assert_eq!(audit.records.len(), 4);
    let base = Url::parse(PAGE_URL).unwrap();
    assert!(
        audit
            .records
            .iter()
            .all(|record| record.document == base.join("child.html").unwrap())
    );
    assert_eq!(
        audit
            .records
            .iter()
            .map(|record| (
                record.script.path_segments().unwrap().next_back().unwrap(),
                record.status
            ))
            .collect::<Vec<_>>(),
        vec![
            ("ok.js", "completed"),
            ("syntax.js", "execution-error"),
            ("runtime.js", "execution-error"),
            ("missing.js", "fetch-failed")
        ]
    );
    assert!(runtime.take_nested_script_audit().is_none());
}

#[test]
fn unknown_frame_mime_uses_positive_html_sniffing_without_promoting_inert_types() {
    for (mime, headers, text, allowed) in [
        (
            None,
            vec![],
            "<!dOcTyPe hTmL><script>parent.mark=1;</script>",
            true,
        ),
        (
            Some("application/unknown"),
            vec![],
            "<HTML><script>parent.mark=1;</script>",
            true,
        ),
        (
            None,
            vec![],
            " \t\n<DIV><script>parent.mark=1;</script>",
            true,
        ),
        (
            None,
            vec![("X-Content-Type-Options", "nosniff")],
            "<!doctype html><script>parent.mark=1;</script>",
            false,
        ),
        (
            Some("text/plain"),
            vec![],
            "<!doctype html><script>parent.mark=1;</script>",
            false,
        ),
        (
            Some("text/html"),
            vec![("Content-Disposition", "attachment")],
            "<!doctype html><script>parent.mark=1;</script>",
            false,
        ),
        (
            None,
            vec![],
            "<SCRIPTURE><script>parent.mark=1;</script>",
            false,
        ),
    ] {
        let (mut dom, mut runtime) = network_page("<iframe src='child.html'></iframe>", true);
        runtime.dispatch_page_load(&mut dom).unwrap();
        settle(&mut dom, &mut runtime);
        let req = runtime.take_pending_fetch_requests().pop().unwrap();
        let mut response = resource("text/html", text);
        response.headers.clear();
        if let Some(mime) = mime {
            response.headers.push(("Content-Type".into(), mime.into()));
        }
        response.headers.extend(
            headers
                .into_iter()
                .map(|(name, value)| (name.into(), value.into())),
        );
        runtime.settle_fetch(&mut dom, req.id, Ok(response));
        settle(&mut dom, &mut runtime);
        assert_eq!(
            run(&mut dom, &mut runtime, "typeof mark"),
            if allowed { "number" } else { "undefined" }
        );
    }
}

#[test]
fn script_content_handler_idl_replacement_does_not_reactivate_unchanged_markup() {
    let html = r#"<script id=s onload="log.push('content')"></script>"#;
    let (mut dom, mut runtime) = network_page(html, true);
    run(
        &mut dom,
        &mut runtime,
        "var log=[];var s=document.getElementById('s');s.onload=()=>log.push('idl');",
    );
    let mut nodes = vec![dom.document()];
    let script = loop {
        let node = nodes.pop().expect("script element");
        if dom.attribute(node, "id").ok().flatten() == Some("s") {
            break node;
        }
        nodes.extend(dom.children(node).unwrap_or_default());
    };
    runtime
        .dispatch_dom_event(&mut dom, script, "load", false, false, false, &[])
        .unwrap();
    run(&mut dom, &mut runtime, "s.onload=null;");
    runtime
        .dispatch_dom_event(&mut dom, script, "load", false, false, false, &[])
        .unwrap();
    run(
        &mut dom,
        &mut runtime,
        r#"s.setAttribute('onload',"log.push('new-content')");"#,
    );
    runtime
        .dispatch_dom_event(&mut dom, script, "load", false, false, false, &[])
        .unwrap();
    assert_eq!(run(&mut dom, &mut runtime, "log.join()"), "idl,new-content");
}

#[test]
fn child_and_its_shadow_realms_share_the_child_module_scope_until_detached() {
    let html = "<body><iframe srcdoc=\"<p>child</p>\"></iframe></body>";
    let (mut dom, mut runtime) = page(html, BTreeMap::new());
    runtime.set_nested_network_allowed(true);
    settle(&mut dom, &mut runtime);
    let child = crate::RealmId(
        runtime
            .contexts
            .iter()
            .position(|context| context.frame.is_some())
            .unwrap(),
    );
    let script = crate::CompiledScript::compile(
        r#"globalThis.s=new ShadowRealm(); globalThis.log=[];
        import('./normal.js').catch(e=>log.push(e.name));
        s.importValue('./shadow.js','x').catch(e=>log.push(e.name));
        s.evaluate("import('./wrapped.js').catch(()=>{}); 0");"#,
        &RuntimeLimits::default(),
    )
    .unwrap();
    runtime
        .with_realm(child, |rt| rt.execute_nested(&mut dom, &script))
        .unwrap();
    let pending = runtime.take_pending_module_loads();
    assert_eq!(pending.len(), 3);
    assert!(pending.iter().all(|request| {
        request.nested_origin.as_deref() == Some("http://example.test")
            && request.referrer == PAGE_URL
    }));
    for request in &pending {
        assert!(runtime.pending_module_load_allowed(&mut dom, request.id));
    }
    run(
        &mut dom,
        &mut runtime,
        "document.querySelector('iframe').remove();",
    );
    for request in &pending {
        assert!(!runtime.pending_module_load_allowed(&mut dom, request.id));
        runtime.reject_dynamic_import(request.id, "detached");
    }
    settle(&mut dom, &mut runtime);
    assert!(runtime.pending_module_load_queue_empty());
}

#[test]
fn child_document_lifecycle_is_independent_and_visible_from_parent() {
    let html = "<body><iframe id=f src='/child' onload=\"marks.push('frame:'+this.contentDocument.readyState+':'+(this.contentDocument.defaultView===this.contentWindow))\"></iframe></body>";
    let child = r"<!doctype html><script>
        parent.marks.push('script:'+document.readyState+':'+parent.document.readyState);
        document.addEventListener('readystatechange',()=>parent.marks.push('state:'+document.readyState));
        document.addEventListener('DOMContentLoaded',e=>parent.marks.push('document:'+document.readyState+':'+(e.target===document)));
        addEventListener('DOMContentLoaded',e=>parent.marks.push('window:'+e.bubbles));
        addEventListener('load',()=>parent.marks.push('load:'+document.readyState));
    </script>";
    let (mut dom, mut runtime) = page(
        html,
        BTreeMap::from([("http://example.test/child".into(), child.into())]),
    );
    runtime.set_document_ready_state(crate::DocumentReadyState::Interactive);
    runtime.set_nested_network_allowed(true);
    run(&mut dom, &mut runtime, "var marks=[];");
    settle(&mut dom, &mut runtime);
    assert_eq!(
        run(&mut dom, &mut runtime, "marks.join(',')"),
        "script:loading:interactive,state:interactive,document:interactive:true,window:true,state:complete,load:complete,frame:complete:true"
    );
    assert_eq!(
        run(
            &mut dom,
            &mut runtime,
            "document.readyState+':'+document.getElementById('f').contentDocument.readyState"
        ),
        "interactive:complete"
    );
}

#[test]
fn iframe_load_idl_replacement_takes_precedence_over_unchanged_markup() {
    let (mut dom, mut runtime) = page(
        "<body><iframe id=f srcdoc='<p>child</p>' onload=\"marks.push('markup')\"></iframe></body>",
        BTreeMap::new(),
    );
    runtime.set_nested_network_allowed(true);
    run(
        &mut dom,
        &mut runtime,
        "var marks=[];document.getElementById('f').onload=()=>marks.push('assigned');",
    );
    settle(&mut dom, &mut runtime);
    assert_eq!(run(&mut dom, &mut runtime, "marks.join(',')"), "assigned");
}

#[test]
fn child_module_reuse_never_keeps_an_inflight_follower_after_detaching() {
    let (mut dom, mut runtime) = page("<iframe srcdoc='<p>child</p>'></iframe>", BTreeMap::new());
    runtime.set_nested_network_allowed(true);
    settle(&mut dom, &mut runtime);
    let child = crate::RealmId(
        runtime
            .contexts
            .iter()
            .position(|ctx| ctx.frame.is_some())
            .unwrap(),
    );
    let script = crate::CompiledScript::compile(
        "globalThis.log=[];import('./x.js').catch(e=>log.push(e.name));import('./x.js').catch(e=>log.push(e.name));",
        &RuntimeLimits::default(),
    ).unwrap();
    runtime
        .with_realm(child, |rt| rt.execute_nested(&mut dom, &script))
        .unwrap();
    let loads = runtime.take_pending_module_loads();
    assert_eq!(loads.len(), 2);
    let url = "http://example.test/x.js";
    assert!(!runtime.reuse_child_module_graph(&mut dom, loads[0].id, url));
    assert!(runtime.reuse_child_module_graph(&mut dom, loads[1].id, url));
    runtime.collect_garbage();
    run(
        &mut dom,
        &mut runtime,
        "document.querySelector('iframe').remove()",
    );
    assert!(!runtime.pending_module_load_allowed(&mut dom, loads[0].id));
    runtime.reject_dynamic_import(loads[0].id, "detached");
    settle(&mut dom, &mut runtime);
    assert!(runtime.pending_module_load_queue_empty());
    assert!(runtime.child_module_loads.is_empty());
}

#[test]
fn cached_child_parse_error_is_gc_rooted_until_the_document_is_replaced() {
    let (mut dom, mut runtime) = page("<iframe srcdoc='<p>child</p>'></iframe>", BTreeMap::new());
    runtime.set_nested_network_allowed(true);
    settle(&mut dom, &mut runtime);
    let child = crate::RealmId(
        runtime
            .contexts
            .iter()
            .position(|ctx| ctx.frame.is_some())
            .unwrap(),
    );
    let script = crate::CompiledScript::compile(
        "import('./x.js').catch(()=>{});",
        &RuntimeLimits::default(),
    )
    .unwrap();
    runtime
        .with_realm(child, |rt| rt.execute_nested(&mut dom, &script))
        .unwrap();
    let loads = runtime.take_pending_module_loads();
    let url = "http://example.test/x.js";
    assert!(!runtime.reuse_child_module_graph(&mut dom, loads[0].id, url));
    runtime.reject_dynamic_import_error(loads[0].id, &crate::JsError::syntax("invalid source", 0));
    settle(&mut dom, &mut runtime);
    let reason = match runtime.child_module_loads.values().next().unwrap() {
        super::module::ChildModuleLoad::ParseError(crate::JsValue::Object(object)) => *object,
        other => panic!("expected real parse error object, got {other:?}"),
    };
    runtime.collect_garbage();
    assert!(runtime.realm.objects().live_slot(reason).is_some());
    run(
        &mut dom,
        &mut runtime,
        "document.querySelector('iframe').remove()",
    );
    let _ = runtime.prepare_connected_frames(&mut dom);
    assert!(runtime.child_module_loads.is_empty());
}
