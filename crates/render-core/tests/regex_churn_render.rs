//! A script-heavy page must reach the same DOM and pixels even when its
//! transient `RegExp` instances cross the collector threshold during one turn.
use render_core::js::JsValue;
use render_core::page::Page;
use render_core::paint::Color;

#[test]
fn regexp_churn_preserves_the_rendered_page() {
    let style = "<style>html,body{margin:0;background:white} \
        #result{display:block;width:96px;height:32px;background:red;color:white} \
        #result.ready{background:rgb(32,128,64)}</style>";
    let mut page = Page::new(&format!(
        "<!doctype html>{style}<body><div id=result>loading</div></body>"
    ));
    page.queue_script(
        r"
            var checksum = 0;
            var survivor = /^keep-[0-9]+$/;
            for (var i = 0; i < 20000; i++) {
                var transient = new RegExp('^row-' + i + '-([a-z]+)$');
                if (transient.test('row-' + i + '-ok')) checksum += i + 1;
            }
            if (checksum !== 200010000 || !survivor.test('keep-42')) {
                throw Error('RegExp state changed while collecting');
            }
            var result = document.getElementById('result');
            result.textContent = String(checksum);
            result.className = 'ready';
            checksum;
        ",
    )
    .expect("queue script");
    let turn = page
        .run_one_turn_reference()
        .expect("page turn completes")
        .expect("queued script runs");
    let outcome = turn.executions[0].result.as_ref().expect("script succeeds");
    assert_eq!(outcome.value, JsValue::Number(200_010_000.0));

    let expected = Page::new(&format!(
        "<!doctype html>{style}<body><div id=result class=ready>200010000</div></body>"
    ));
    let actual = &page.snapshot().raster.surface;
    assert_eq!(actual.pixel(90, 29), Some(Color::rgb(32, 128, 64)));
    assert_eq!(actual.pixels(), expected.snapshot().raster.surface.pixels());
}
