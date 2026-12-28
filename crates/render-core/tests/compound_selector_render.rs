//! Common base classes paired with per-item variants must still render and
//! respond to script-driven class changes through the ordinary page pipeline.
use std::fmt::Write as _;

use render_core::js::JsValue;
use render_core::page::Page;
use render_core::paint::Color;

#[test]
fn compound_selector_page_matches_static_expected_pixels_after_script_mutation() {
    let mut css = String::from(
        "<style>html,body{margin:0;background:white}main{display:grid;grid-template-columns:repeat(4,100px);gap:2px}
        .row{height:24px;box-sizing:border-box;background:#f00}
        .row.active{background:rgb(32,128,64)}",
    );
    for i in 0..1024 {
        if i % 2 == 0 {
            write!(css, ".row.variant-{i}{{border-left:1px solid black}}").unwrap();
        } else {
            write!(css, ".variant-{i}.row{{border-left:1px solid black}}").unwrap();
        }
    }
    css.push_str("</style>");
    let mut page = Page::new(&format!("<!doctype html>{css}<main id=rows></main>"));
    page.queue_script(
        r"
        var root=document.getElementById('rows');
        for(var i=0;i<64;i++){
            var row=document.createElement('div');
            row.className='row variant-'+i;
            row.textContent='Item '+i;
            root.appendChild(row);
        }
        for(var i=0;i<64;i+=2){
            root.children[i].className='row active variant-'+i;
        }
        root.children.length;
        ",
    )
    .expect("queue script");
    let turn = page
        .run_one_turn_reference()
        .expect("page turn")
        .expect("script runs");
    assert_eq!(
        turn.executions[0]
            .result
            .as_ref()
            .expect("script succeeds")
            .value,
        JsValue::Number(64.0)
    );

    let mut html = format!("<!doctype html>{css}<main id=rows>");
    for i in 0..64 {
        let active = if i % 2 == 0 { " active" } else { "" };
        write!(html, "<div class='row{active} variant-{i}'>Item {i}</div>").unwrap();
    }
    html.push_str("</main>");
    let expected = Page::new(&html);
    let actual = &page.snapshot().raster.surface;
    assert_eq!(actual.pixel(90, 20), Some(Color::rgb(32, 128, 64)));
    assert_eq!(actual.pixel(192, 20), Some(Color::rgb(255, 0, 0)));
    assert_eq!(actual.pixels(), expected.snapshot().raster.surface.pixels());
}
