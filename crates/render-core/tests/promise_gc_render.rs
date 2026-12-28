//! Settled payload reclamation must preserve real Page jobs, DOM and pixels.
use render_core::js::FetchOutcome;
use render_core::page::Page;
use render_core::paint::Color;
use std::time::Duration;
use url::Url;

#[test]
fn promise_gc_preserves_delayed_reactions_fetch_and_rendered_page() {
    let style = "<style>html,body{margin:0;background:white} \
        #result{display:block;width:200px;height:32px;background:red;color:white} \
        #result.ready{background:rgb(32,128,64)}</style>";
    let url = Url::parse("https://example.test/").unwrap();
    let mut page = Page::with_url(
        &format!("<!doctype html>{style}<body><div id=result>loading</div></body>"),
        &url,
    );
    page.queue_script(
        r#"
        var live = Promise.resolve("kept");
        var rejected = Promise.reject("reason");
        var result = document.getElementById("result");
        (function() {
            var text = "abcdefgh".repeat(128);
            for (let i = 0; i < 2000; i++) {
                Promise.resolve(text + i);
                Promise.reject(text + ":" + i);
            }
        })();
        var network = fetch("/ok");
    "#,
    )
    .unwrap();
    let turn = page.run_one_turn_reference().unwrap().unwrap();
    assert!(turn.executions[0].result.is_ok());
    let requests = page.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    page.runtime_mut().collect_garbage();
    page.queue_script(
        r#"
        (async () => {
            var value = await live;
            var reason = await rejected.catch(x => x);
            var response = await network;
            result.textContent = value + ":" + reason + ":" + response.status;
            result.className = "ready";
        })();
    "#,
    )
    .unwrap();
    page.run_one_turn_reference().unwrap().unwrap();
    page.runtime_mut().collect_garbage();
    page.queue_fetch_response(
        requests[0].id,
        Ok(FetchOutcome {
            status: 200,
            status_text: "OK".into(),
            headers: Vec::new(),
            body: Vec::new(),
        }),
    )
    .unwrap();
    page.runtime_mut().collect_garbage();
    page.pump_until_idle_reference(Duration::ZERO).unwrap();
    let expected = Page::new(&format!(
        "<!doctype html>{style}<body><div id=result class=ready>kept:reason:200</div></body>"
    ));
    assert_eq!(
        page.snapshot().raster.surface.pixel(190, 29),
        Some(Color::rgb(32, 128, 64))
    );
    assert_eq!(
        page.snapshot().raster.surface.pixels(),
        expected.snapshot().raster.surface.pixels()
    );
}
