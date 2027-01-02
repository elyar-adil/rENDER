#![allow(clippy::float_cmp)]

use crate::PhysicalRect;
use crate::fragment::{Fragment, FragmentKind};
use crate::geometry::EdgeSizes;
use crate::tree::{FormattingLimits, build_formatting_tree};
use render_css::cascade::{CascadeInput, CascadeOrigin};
use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
use render_css::container::{ContainerContext, ContainerGeometry, ContainerType};
use render_css::selector::{MatchContext, parse_selector_list, select_all};
use render_css::stylesheet::parse_stylesheet;
use render_dom::NodeId;
use render_html::parse_document;

use crate::solver::{
    ImageResourceProvider, LayoutDiagnosticCode, LayoutLimits, LayoutOptions, SimpleTextMeasurer,
    layout_formatting_tree, layout_formatting_tree_with_containers,
    layout_formatting_tree_with_images,
};

pub(super) fn pipeline(
    html: &str,
    css: &str,
    width: f32,
) -> (
    render_html::ParseOutput,
    std::collections::BTreeMap<render_dom::NodeId, render_css::computed::ComputedStyle>,
    crate::solver::LayoutOutput,
) {
    pipeline_with_options(
        html,
        css,
        LayoutOptions {
            viewport: crate::PhysicalSize {
                width,
                height: 600.0,
            },
            ..LayoutOptions::default()
        },
    )
}

pub(super) fn pipeline_with_options(
    html: &str,
    css: &str,
    options: LayoutOptions,
) -> (
    render_html::ParseOutput,
    std::collections::BTreeMap<render_dom::NodeId, render_css::computed::ComputedStyle>,
    crate::solver::LayoutOutput,
) {
    let output = parse_document(html);
    let sheet = parse_stylesheet(css);
    let styles = compute_document_styles(
        &output.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let layout = layout_formatting_tree(
        &output.dom,
        &formatting,
        &styles,
        options,
        &SimpleTextMeasurer,
    );
    (output, styles, layout)
}

pub(super) fn find(dom: &render_dom::Dom, selector: &str) -> render_dom::NodeId {
    let selector = parse_selector_list(selector).unwrap();
    select_all(dom, dom.document(), &selector, &MatchContext::default())[0]
}

pub(super) fn fragment(layout: &crate::solver::LayoutOutput, source: NodeId) -> &Fragment {
    layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(source))
        .unwrap_or_else(|| panic!("no fragment for the requested element"))
}

#[test]
fn intrinsic_sizing_observation_preserves_layout_and_ordered_diagnostics() {
    let (parsed, styles, _) = pipeline(
        "<!doctype html><main><div id='a'>one</div><div id='b'>two</div><div id='c'>three</div><div id='d'>four</div><div id='e'>five</div></main>",
        "html, body, main, div { display:block } #a {width:min-content} #b {width:max-content} #c {width:fit-content} #d {width:fit-content(50px)} #e {width:stretch}",
        400.0,
    );
    let formatting = build_formatting_tree(&parsed.dom, &styles, &FormattingLimits::default());
    let render = |enabled| {
        super::TEST_INTRINSIC_SIZING_OBSERVATION.with(|flag| {
            let original = flag.replace(Some(enabled));
            let output = layout_formatting_tree(
                &parsed.dom,
                &formatting,
                &styles,
                LayoutOptions::default(),
                &SimpleTextMeasurer,
            );
            flag.set(original);
            output
        })
    };
    let off = render(false);
    let on = render(true);
    assert_eq!(off, on);
    // The ordinary block preferred intrinsic width keywords are now
    // implemented. Observation must not change layout or diagnostics; the
    // unimplemented function and stretch width must still report refusal.
    for id in ["#a", "#b", "#c"] {
        let node = find(&parsed.dom, id);
        assert!(
            !off.diagnostics
                .iter()
                .any(|diagnostic| diagnostic.node == Some(node)
                    && diagnostic.code == LayoutDiagnosticCode::IntrinsicSizingNotImplemented)
        );
        assert!(fragment(&off, node).rect.size.width < 400.0);
    }
    for id in ["#d", "#e"] {
        let node = find(&parsed.dom, id);
        assert!(
            off.diagnostics
                .iter()
                .any(|diagnostic| diagnostic.node == Some(node)
                    && diagnostic.code == LayoutDiagnosticCode::IntrinsicSizingNotImplemented)
        );
    }
}

#[test]
fn fit_content_block_and_positioned_box_use_intrinsic_width_and_auto_margins() {
    let (parsed, _, layout) = pipeline(
        "<!doctype html><div id=host><div id=empty class=abs></div><div id=child class=abs><span class=content></span></div><div id=edges class=abs><span class=content></span></div><div id=limit class=abs></div><div id=offset class=abs><span class=content></span></div></div><div id=normal><span class=content></span></div><div id=normaledges><span class=content></span></div>",
        "html,body,div,span{display:block;margin:0}*{box-sizing:border-box} #host{position:relative;width:640px;height:220px}.abs{position:absolute;left:0;right:0;margin-left:auto;margin-right:auto;width:fit-content;max-width:100%;height:20px}.content{display:block;width:60px;height:12px}#empty{top:0}#child{top:30px}#edges{top:60px;padding:3px 10px;border:2px solid}#limit{top:90px;min-width:100px}#normal{margin-left:auto;margin-right:auto;width:fit-content;max-width:100%;height:20px}#offset{top:120px;left:70px;right:30px}#normaledges{box-sizing:border-box;padding:3px 10px;border:2px solid;width:fit-content}",
        800.0,
    );
    // This neutral fixture was measured in Chrome with the same 800 CSS
    // pixel containing width; the empty positioned box must not stretch.
    for (id, x, y, width, height) in [
        ("#empty", 320.0, 0.0, 0.0, 20.0),
        ("#child", 290.0, 30.0, 60.0, 20.0),
        ("#edges", 278.0, 60.0, 84.0, 20.0),
        ("#limit", 270.0, 90.0, 100.0, 20.0),
        ("#offset", 310.0, 120.0, 60.0, 20.0),
        ("#normal", 370.0, 220.0, 60.0, 20.0),
        ("#normaledges", 0.0, 240.0, 84.0, 22.0),
    ] {
        let rect = fragment(&layout, find(&parsed.dom, id)).rect;
        assert_eq!(
            (
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height
            ),
            (x, y, width, height),
            "{id}"
        );
    }
}

#[test]
fn intrinsic_block_width_counts_adjacent_float_run_and_percentage_padding() {
    let (parsed, _, layout) = pipeline(
        "<!doctype html><div class=host><div id=wide class=stf><div class=flt></div><div class=flt></div></div></div><div class='host small'><div id=small class=stf><div class=flt></div><div class=flt></div></div></div><div class=host><div id=minimum class='stf minimum'><div class=flt></div><div class=flt></div></div></div><div class=host><div id=maximum class='stf maximum'><div class=flt></div><div class=flt></div></div></div><div class=host><div id=clear class=stf><div class=flt></div><div class='flt clear'></div></div></div>",
        "html,body,div {display:block;margin:0}.host{width:400px;height:120px}.stf{width:fit-content;padding-left:20%;height:110px}.flt{float:left;width:50px;height:100px}.small{width:100px}.minimum{width:min-content}.maximum{width:max-content}.clear{clear:left}",
        800.0,
    );
    for (id, width) in [
        ("#wide", 180.0),
        ("#small", 100.0),
        ("#minimum", 130.0),
        ("#maximum", 180.0),
        ("#clear", 130.0),
    ] {
        assert_eq!(
            fragment(&layout, find(&parsed.dom, id)).rect.size.width,
            width,
            "{id}"
        );
    }
}

#[test]
fn zoom_scales_lengths_once_and_preserves_containing_block_percentages() {
    let (parsed, styles, layout) = pipeline(
        "<!doctype html><main><div id=a>hello</div><div id=b></div><div id=c></div></main>",
        "html,body,main,div {display:block;margin:0}
         main {zoom:50%;width:400px;margin:auto;font-size:20px;line-height:30px}
         #a {width:calc(100% - 20px);padding-left:1em}
         #b {zoom:2;width:50%;height:2rem}
         #c {width:10vw;height:1em}",
        600.0,
    );
    let rect = |id| fragment(&layout, find(&parsed.dom, id)).rect;
    assert_eq!(rect("main").origin.x, 200.0);
    assert_eq!(rect("#a").size.width, 200.0);
    assert_eq!(rect("#b").size.width, 100.0);
    assert_eq!(rect("#b").size.height, 32.0);
    assert_eq!(rect("#c").size.width, 30.0);
    assert_eq!(rect("#c").size.height, 10.0);
    let child = &styles[&find(&parsed.dom, "#a")];
    assert_eq!(child.typed("zoom").unwrap().to_css(), "1");
    assert_eq!(child.effective_zoom(), 0.5);
    let (text, rect) = layout
        .fragments
        .iter()
        .find_map(|f| match &f.kind {
            FragmentKind::Text(text) => Some((text, f.rect)),
            FragmentKind::Box(_) => None,
        })
        .unwrap();
    assert_eq!(text.font_size, 10.0);
    assert_eq!(rect.size.height, 15.0);
    assert_eq!(rect.origin.x, 210.0);
}

#[test]
fn inline_text_uses_computed_font_size_and_line_height() {
    let (_, _, layout) = pipeline(
        "<!doctype html><body><p id='large'>hello</p></body>",
        "html, body, p { display:block; margin:0 } #large { font-size:24px; line-height:36px }",
        400.0,
    );
    let text = layout
        .fragments
        .iter()
        .find(|fragment| matches!(fragment.kind, FragmentKind::Text(_)))
        .expect("paragraph text fragment");
    let FragmentKind::Text(text_data) = &text.kind else {
        unreachable!();
    };
    assert_eq!(text_data.font_size, 24.0);
    assert_eq!(text.rect.size.height, 36.0);
    // §10.8.1 half-leading is split above and below: (36 - 24) / 2 = 6px,
    // and the nominal ascent is 0.8em = 19.2px.
    assert!((text_data.baseline - 25.2).abs() < 0.01);
}

#[test]
fn shrink_to_fit_float_sums_adjacent_floats() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='nav'><a>news</a><a>sports</a><a>finance</a></div></body>",
        "html, body, #nav, #nav a { display:block; margin:0 } \
         #nav { float:left } #nav a { float:left; margin-right:14px }",
        800.0,
    );
    let nav = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#nav")))
        .expect("navigation float fragment");
    // Each link is a separate float. A shrink-to-fit parent must reserve
    // the whole run, otherwise real news-site navigation collapses into a
    // vertical column at the left edge.
    assert!(
        nav.rect.size.width > 100.0,
        "adjacent floats were collapsed: {nav:?}"
    );
}

#[test]
#[ignore = "manual fixture probe for the live 163 homepage"]
fn probe_live_163_navigation_width() {
    let html = std::fs::read_to_string("../../.diag/163.html").expect("163 html fixture");
    let css_text = std::fs::read_to_string("../../.diag/163-main.css").expect("163 css fixture");
    let output = parse_document(&html);
    let sheet = parse_stylesheet(&css_text);
    let styles = compute_document_styles(
        &output.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let layout = layout_formatting_tree(
        &output.dom,
        &formatting,
        &styles,
        LayoutOptions {
            viewport: crate::PhysicalSize {
                width: 1770.0,
                height: 1026.0,
            },
            ..LayoutOptions::default()
        },
        &SimpleTextMeasurer,
    );
    let nav = find(&output.dom, ".nav-list");
    let style = styles.get(&nav).expect("nav style");
    eprintln!(
        "nav style float={:?} display={:?}",
        style.typed("float"),
        style.typed("display")
    );
    let mut ancestor = output.dom.parent(nav);
    for _ in 0..6 {
        let Some(id) = ancestor else { break };
        eprintln!(
            "ancestor {id:?} style={:?}",
            styles.get(&id).and_then(|s| s.typed("display"))
        );
        ancestor = output.dom.parent(id);
    }
    for node in formatting.iter().filter(|node| node.source == Some(nav)) {
        eprintln!(
            "nav formatting kind={:?} children={:?}",
            node.kind, node.children
        );
        for child in &node.children {
            let n = formatting.get(*child).expect("child");
            let child_style = n.source.and_then(|source| styles.get(&source));
            eprintln!(" child {:?} source={:?} kind={:?}", child, n.source, n.kind);
            if n.source.is_some() {
                eprintln!("   children={:?}", n.children);
            }
            if let Some(style) = child_style {
                eprintln!(
                    "   style float={:?} display={:?}",
                    style.typed("float"),
                    style.typed("display")
                );
            }
            eprintln!(
                "   fragment={:?}",
                layout
                    .fragments
                    .iter()
                    .find(|fragment| fragment.source == n.source)
            );
        }
    }
    let nav_fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(nav));
    eprintln!("nav fragment={nav_fragment:?}");
    eprintln!(
        "fragments={} diagnostics={:?}",
        layout.fragments.iter().count(),
        layout.diagnostics.len()
    );
    eprintln!(
        "source first-anchor fragments={:?}",
        layout
            .fragments
            .iter()
            .filter(|f| f.source == Some(NodeId::from_u64(1047)))
            .count()
    );
}

#[test]
fn text_align_centers_inline_text_inside_a_fixed_width_box() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><button id=search>go</button></body>",
        "html, body, button { display:block; margin:0 } #search { width:100px; height:30px; text-align:center }",
        240.0,
    );
    let button = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#search")))
        .expect("button fragment");
    let text_node = output.dom.children(find(&output.dom, "#search")).unwrap()[0];
    let text = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(text_node))
        .expect("button text fragment");
    let expected_center = button.rect.origin.x + button.rect.size.width / 2.0;
    let actual_center = text.rect.origin.x + text.rect.size.width / 2.0;
    assert!((actual_center - expected_center).abs() < 0.01);
    assert!(text.rect.origin.x > button.rect.origin.x);
}

#[test]
fn border_box_percentage_width_includes_padding_in_the_used_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='outer'><div id='box'>x</div></div></body>",
        "html, body, #outer, #box { display:block; margin:0 } #outer { width:700px } #box { box-sizing:border-box; width:100%; padding-left:160px; padding-right:160px }",
        800.0,
    );
    let box_node = find(&output.dom, "#box");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(box_node))
        .expect("box fragment");
    assert_eq!(fragment.rect.size.width, 700.0);
    let FragmentKind::Box(geometry) = &fragment.kind else {
        panic!("expected box fragment")
    };
    assert_eq!(geometry.content_rect.size.width, 380.0);
}

#[test]
fn absolute_box_with_top_and_bottom_stretches_to_the_containing_block() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='outer'><div id='inner'>x</div></div></body>",
        "html, body, #outer, #inner { display:block; margin:0 } \
         #outer { position:relative; width:700px; height:536px } \
         #inner { position:absolute; top:0; right:0; bottom:0; left:0 }",
        800.0,
    );
    let inner = find(&output.dom, "#inner");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(inner))
        .expect("inner fragment");
    assert_eq!(fragment.rect.size.width, 700.0);
    assert_eq!(fragment.rect.size.height, 536.0);
}

#[test]
fn inset_anchored_inline_absolute_uses_final_auto_height_padding_box() {
    for display in ["inline", "inline-block", "inline-flex"] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id=profile><button id=hit></button><div id=content></div></div></body>",
            &format!(
                "html,body,div{{display:block;margin:0}} *{{box-sizing:border-box}} \
                 #profile{{position:relative;width:284px;min-height:36px;padding:6px}} \
                 #hit{{display:{display};position:absolute;inset:0;border:0;padding:0}} #content{{height:40px}}"
            ),
            400.0,
        );
        let profile = fragment(&layout, find(&output.dom, "#profile")).rect;
        let hit = fragment(&layout, find(&output.dom, "#hit")).rect;
        assert_eq!(profile.size.height, 52.0, "{display}");
        assert_eq!(hit, profile, "{display}");
    }
}

#[test]
fn fully_inset_absolute_inline_does_not_split_the_surrounding_line() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=host><span id=before>A</span><span id=overlay></span><span id=after>B</span></div></body>",
        "html,body,div{display:block;margin:0} span{display:inline} #host{position:relative;width:180px;padding:5px} \
         #overlay{display:inline-flex;position:absolute;inset:0}",
        400.0,
    );
    let host = fragment(&layout, find(&output.dom, "#host")).rect;
    let overlay = fragment(&layout, find(&output.dom, "#overlay")).rect;
    assert_eq!(overlay, host);
    let text_rect = |expected| {
        layout
            .fragments
            .iter()
            .find_map(|fragment| match &fragment.kind {
                FragmentKind::Text(text) if text.text == expected => Some(fragment.rect),
                _ => None,
            })
            .expect("surrounding text remains in the line")
    };
    let before = text_rect("A");
    let after = text_rect("B");
    assert_eq!(before.origin.y, after.origin.y);
    assert!(after.origin.x > before.origin.x);
}

#[test]
fn growing_column_item_gives_absolute_children_its_final_height() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='form'><div id='main'><div id='abs'></div></div></div></body>",
        "html, body, #form, #main, #abs { display:block; margin:0 } \
         #form { display:flex; flex-direction:column; width:700px; height:536px } \
         #main { flex-grow:1; position:relative } \
         #abs { position:absolute; top:0; right:0; bottom:0; left:0 }",
        800.0,
    );
    let main = find(&output.dom, "#main");
    let main_fragment = layout
        .fragments
        .iter()
        .filter(|fragment| fragment.source == Some(main))
        .last()
        .expect("main fragment");
    assert_eq!(main_fragment.rect.size.height, 536.0);
    let abs = find(&output.dom, "#abs");
    let abs_fragment = layout
        .fragments
        .iter()
        .filter(|fragment| fragment.source == Some(abs))
        .last()
        .expect("absolute fragment");
    assert_eq!(abs_fragment.rect.size.height, 536.0);
}

#[test]
fn flex_item_border_box_percentage_width_leaves_room_for_padding() {
    for direction in ["row", "column"] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='outer'><div id='box'>x</div></div></body>",
            &format!(
                "html, body, #outer, #box {{ display:block; margin:0 }} \
                 #outer {{ display:flex; flex-direction:{direction}; width:700px }} \
                 #box {{ box-sizing:border-box; width:100%; padding-left:160px; padding-right:160px }}"
            ),
            800.0,
        );
        let box_node = find(&output.dom, "#box");
        let fragment = layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(box_node))
            .expect("box fragment");
        assert_eq!(fragment.rect.size.width, 700.0, "{direction}");
        let FragmentKind::Box(geometry) = &fragment.kind else {
            panic!("expected box fragment")
        };
        assert_eq!(geometry.content_rect.size.width, 380.0, "{direction}");
    }
}

#[test]
fn block_width_resolves_mixed_percentages_box_sizing_and_auto_margins() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='box'></div></body>",
        "html, body { display:block; margin-left:0; margin-right:0 } #box { display:block; width:calc(50% - 20px); padding-left:10px; padding-right:10px; border-left-width:5px; border-right-width:5px; border-left-style:solid; border-right-style:solid; margin-left:auto; margin-right:auto }",
        800.0,
    );
    let box_node = find(&output.dom, "#box");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(box_node))
        .unwrap();
    let FragmentKind::Box(geometry) = &fragment.kind else {
        panic!("expected box fragment")
    };
    assert_eq!(geometry.content_rect.size.width, 380.0);
    assert_eq!(geometry.margin.left, 195.0);
    assert_eq!(geometry.margin.right, 195.0);
    assert_eq!(fragment.rect.size.width, 410.0);
}

#[test]
fn auto_inline_block_max_content_includes_fixed_atomic_children() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='outer'><div id='sites'><span></span><span></span><span></span><span></span><span></span><span></span><span></span><span></span></div></div></body>",
        "html, body, #outer { display:block; margin:0 } #outer { width:1190px } #sites, #sites > span { display:inline-block } #sites > span { box-sizing:border-box; width:106px; height:20px; margin-left:23px }",
        1190.0,
    );
    let sites = find(&output.dom, "#sites");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(sites))
        .expect("sites fragment");
    let FragmentKind::Box(geometry) = &fragment.kind else {
        panic!("expected atomic box fragment")
    };
    assert_eq!(geometry.content_rect.size.width, 1032.0);
}

#[test]
fn inline_flex_intrinsic_width_sums_items_inside_an_inline_block() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='form'><div id='row'><div id='left'></div><div id='right'></div></div><div id='submit'></div></div></body>",
        "html, body { display:block; margin:0 } \
         #form { display:inline-block } \
         #row { display:inline-flex } \
         #left { display:block; width:100px; height:20px; margin-right:10px } \
         #right { display:block; width:50px; height:20px } \
         #submit { display:inline-block; width:50px; height:20px }",
        800.0,
    );
    let form = find(&output.dom, "#form");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(form))
        .expect("form fragment");
    // The row's main size is 100 + 10 + 50, not its widest item; the submit
    // button then shares the same anonymous line, for 160 + 50.
    assert_eq!(fragment.rect.size.width, 210.0);
}

#[test]
fn absolutely_positioned_flex_item_does_not_grow_intrinsic_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='row'><div id='item'></div><div id='badge'></div></div></body>",
        "html, body { display:block; margin:0 } \
         #row { display:inline-flex } \
         #item { display:block; width:100px; height:20px } \
         #badge { position:absolute; display:block; width:30px; height:20px }",
        800.0,
    );
    let row = find(&output.dom, "#row");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(row))
        .expect("row fragment");
    assert_eq!(fragment.rect.size.width, 100.0);
}

#[test]
fn absolutely_positioned_inline_child_does_not_contribute_to_shrink_to_fit_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='search'><div id='logo'></div><div id='toggle'></div><div id='form'></div></div></body>",
        "html, body { display:block; margin:0 } \
         #search { display:block; position:absolute; left:0; top:0 } \
         #logo { display:inline-block; width:100px; height:20px; margin-right:10px } \
         #toggle { position:absolute; display:inline-block; left:0; width:30px; height:20px } \
         #form { display:inline-block; width:50px; height:20px }",
        800.0,
    );
    let search = find(&output.dom, "#search");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(search))
        .expect("search fragment");
    assert_eq!(fragment.rect.size.width, 160.0);
}

#[test]
fn positioned_shrink_to_fit_includes_nested_minimum_and_outer_edges() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=host><div id=panel><div id=frame>\
         <div id=content></div><div id=overlay></div></div></div></div></body>",
        "html,body,div {display:block;margin:0} #host {position:relative;width:50px}\
         #panel {position:absolute;left:50%} #frame {border:1px solid;max-width:100%}\
         #content {box-sizing:border-box;min-width:359px;padding:20px}\
         #overlay {position:absolute;width:900px}",
        800.0,
    );
    for (id, width) in [("#panel", 361.0), ("#frame", 361.0), ("#content", 359.0)] {
        assert_eq!(
            fragment(&layout, find(&output.dom, id)).rect.size.width,
            width
        );
    }
}

#[test]
fn positioned_shrink_to_fit_accounts_for_insets_and_cyclic_maximum() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=start>aaaa aaaa aaaa aaaa aaaa aaaa</div>\
         <div id=end>aaaa aaaa aaaa aaaa aaaa aaaa</div>\
         <div id=outer><div id=inner></div></div></body>",
        "html,body,div {display:block;margin:0} body>div {position:absolute}\
         #start {left:40px} #end {right:30px}\
         #inner {width:70px;max-width:100%;padding:4px;margin:3px}",
        180.0,
    );
    for (id, width) in [("#start", 140.0), ("#end", 150.0), ("#outer", 84.0)] {
        assert_eq!(
            fragment(&layout, find(&output.dom, id)).rect.size.width,
            width
        );
    }
}

#[test]
fn row_stretch_uses_clamped_height_for_nested_alignment_and_percentages() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=row><div id=box><div id=item></div></div></div></body>",
        "html,body,div {display:block;margin:0} #row {display:flex;height:135px;min-height:155px}\
         #box {display:flex;width:100%;align-items:flex-end}\
         #item {height:50%;margin-bottom:10px;width:80px}",
        800.0,
    );
    let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
    assert_eq!(rect("#box").size.height, 155.0);
    assert_eq!(rect("#item").size.height, 77.5);
    assert_eq!(rect("#item").origin.y, 67.5);
}

#[test]
fn stretched_row_item_honors_own_edges_and_maximum_before_child_layout() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=row><div id=box><div id=item></div></div></div></body>",
        "html,body,div {display:block;margin:0} #row {display:flex;height:200px;max-height:160px}\
         #box {width:100%;margin:10px;padding:5px;box-sizing:border-box;max-height:120px}\
         #item {height:50%}",
        800.0,
    );
    let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
    assert_eq!(rect("#box").size.height, 120.0);
    assert_eq!(rect("#item").size.height, 55.0);
}

#[test]
fn border_box_min_max_width_constrain_the_border_box() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='min'></div><div id='max'></div></body>",
        "html, body, div { display:block; margin:0 } div { box-sizing:border-box; padding-left:10px; padding-right:10px; border-left:5px solid; border-right:5px solid } #min { width:20px; min-width:100px } #max { width:200px; max-width:120px }",
        800.0,
    );
    let fragment_for = |selector| {
        let node = find(&output.dom, selector);
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(node))
            .expect("box fragment")
    };
    assert_eq!(fragment_for("#min").rect.size.width, 100.0);
    assert_eq!(fragment_for("#max").rect.size.width, 120.0);
}

#[test]
fn intrinsic_block_limits_use_in_flow_contents_and_fixed_grid_tracks() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='min'><div class='child'></div></div>\
         <div id='max'><div class='child'></div></div>\
         <div id='grid-min'></div><div id='grid-max'></div>\
         <div id='empty'><div class='positioned'></div></div></body>",
        "html, body, div { display:block; margin:0 } .child { height: 65px } \
         #min, #grid-min { height:0; min-block-size:max-content } \
         #max, #grid-max, #empty { height:180px; max-height:min-content } \
         #grid-min, #grid-max { display:grid; grid-template-rows:30px 20px; row-gap:8px } \
         .positioned { position:absolute; width:100px; height:30px }",
        400.0,
    );
    assert!(layout.diagnostics.is_empty(), "{:?}", layout.diagnostics);
    for (selector, height) in [
        ("#min", 65.0),
        ("#max", 65.0),
        ("#grid-min", 58.0),
        ("#grid-max", 58.0),
        ("#empty", 0.0),
    ] {
        assert_eq!(
            fragment(&layout, find(&output.dom, selector))
                .rect
                .size
                .height,
            height,
            "{selector}"
        );
    }
}

#[test]
fn intrinsic_limits_ignore_the_preferred_size_and_account_for_box_edges_once() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='min'><div></div></div>\
         <div id='max'><div></div></div><div id='conflict'><div></div></div></body>",
        "html, body, div { display:block; margin:0 } \
         body > div { position:absolute; padding:5px; border:1px solid; box-sizing:border-box } \
         div > div { width:80px; height:45px; padding:4px; margin:0 2px; border:1px solid } \
         #min { width:0; height:0; min-width:max-content; min-height:max-content } \
         #max { width:200px; height:200px; max-inline-size:max-content; max-block-size:max-content } \
         #conflict { width:120px; height:120px; max-width:30px; min-width:min-content; min-height:90px; max-height:max-content }",
        400.0,
    );
    assert!(layout.diagnostics.is_empty(), "{:?}", layout.diagnostics);
    for selector in ["#min", "#max", "#conflict"] {
        let size = fragment(&layout, find(&output.dom, selector)).rect.size;
        assert_eq!(size.width, 106.0, "{selector}");
        assert_eq!(
            size.height,
            if selector == "#conflict" { 90.0 } else { 67.0 },
            "{selector}"
        );
    }
}

#[test]
fn intrinsic_limits_on_replaced_content_preserve_the_natural_size() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><img id='logo' src='x.png' width='80' height='55'></body>",
        "html, body, img { display:block; margin:0 } \
         img { width:180px; height:155px; max-width:max-content; max-height:max-content }",
        400.0,
    );
    assert_eq!(
        fragment(&layout, find(&output.dom, "#logo")).rect,
        PhysicalRect::new(0.0, 0.0, 80.0, 55.0)
    );
}

#[test]
fn intrinsic_inline_limits_distinguish_breaks_and_exclude_positioned_children() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='min'>ab cdef</div>\
         <div id='max'>ab cdef<div id='floating'></div></div></body>",
        "html, body, div { display:block; margin:0; font-size:16px } \
         #min { width:0; min-width:min-content } #max { width:240px; max-width:max-content } \
         #floating { position:absolute; width:300px }",
        400.0,
    );
    assert_eq!(
        fragment(&layout, find(&output.dom, "#min")).rect.size.width,
        32.0
    );
    assert_eq!(
        fragment(&layout, find(&output.dom, "#max")).rect.size.width,
        6.0 * 8.0 + 4.0 // Six narrow glyphs and one 0.25em proportional space.
    );
}

#[test]
fn block_height_applies_min_max_and_border_box_constraints() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=min>x</div><div id=max>x</div><div id=conflict></div><div id=border></div></body>",
        "html, body, div { display:block; margin:0 } #min { min-height:80px } #max { height:100px; max-height:40px } #conflict { height:20px; min-height:60px; max-height:40px } #border { box-sizing:border-box; min-height:50px; padding-top:10px; padding-bottom:10px; border-top:2px solid; border-bottom:2px solid }",
        800.0,
    );
    let fragment_for = |selector| {
        let node = find(&output.dom, selector);
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(node))
            .expect("box fragment")
    };

    assert_eq!(fragment_for("#min").rect.size.height, 80.0);
    assert_eq!(fragment_for("#max").rect.size.height, 40.0);
    assert_eq!(fragment_for("#conflict").rect.size.height, 60.0);
    assert_eq!(fragment_for("#border").rect.size.height, 50.0);
}

#[test]
fn vertical_legacy_line_clamp_keeps_inline_content_in_flow_and_clamps_used_height() {
    fn text_in_subtree(
        layout: &crate::solver::LayoutOutput,
        root: crate::FragmentId,
        texts: &mut Vec<(String, f32)>,
    ) {
        let Some(fragment) = layout.fragments.get(root) else {
            return;
        };
        if let FragmentKind::Text(text) = &fragment.kind {
            texts.push((text.text.clone(), fragment.rect.origin.y));
        }
        for child in &fragment.children {
            text_in_subtree(layout, *child, texts);
        }
    }
    let (output, _, layout) = pipeline(
        "<!doctype html><div id=short>one <span>two</span></div><div id=long>one two three four five six seven eight nine ten</div><div id=next>next</div><div id=inline>one two three four five</div><div id=ordinary>one two three four</div>",
        "html,body {display:block;margin:0;font:20px/20px monospace; font-size:20px; line-height:20px} div {width:120px;display:-webkit-box;-webkit-box-orient:vertical;-webkit-line-clamp:2;overflow:hidden;text-overflow:ellipsis} #inline {display:-webkit-inline-box} #ordinary {display:block;overflow:visible}",
        800.0,
    );
    let rect_for = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect_for("#short").size.height, 20.0);
    assert_eq!(rect_for("#long").size.height, 40.0);
    assert_eq!(rect_for("#next").origin.y, 60.0);
    assert_eq!(rect_for("#inline").size.height, 40.0);
    assert!(rect_for("#ordinary").size.height > 20.0);
    let mut long_texts = Vec::new();
    text_in_subtree(
        &layout,
        fragment(&layout, find(&output.dom, "#long")).id,
        &mut long_texts,
    );
    assert!(
        long_texts.iter().any(|(text, _)| text.ends_with('…')),
        "{long_texts:?}"
    );
    assert!(
        long_texts
            .iter()
            .any(|(text, y)| !text.is_empty() && *y >= rect_for("#long").bottom()),
        "overflow text was lost: {long_texts:?}"
    );
    let mut short_texts = Vec::new();
    text_in_subtree(
        &layout,
        fragment(&layout, find(&output.dom, "#short")).id,
        &mut short_texts,
    );
    assert!(short_texts.iter().all(|(text, _)| !text.contains('…')));
}

#[test]
fn legacy_163_news_display_values_keep_rows_in_normal_flow() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><ul id=news><li id=first><a>first</a></li><li id=second><a>second</a></li></ul></body>",
        "html, body, ul { display:block; margin:0 } #news li { display:-webkit-box; height:30px; line-height:30px; overflow:hidden } a { display:inline }",
        800.0,
    );
    let rect_for = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .map(|fragment| fragment.rect)
            .expect("news row fragment")
    };

    assert_eq!(rect_for("#first").origin.y, 0.0);
    assert_eq!(rect_for("#second").origin.y, 30.0);
    assert_eq!(rect_for("#first").size.height, 30.0);
}

#[test]
fn generated_clearance_and_nested_floats_reserve_space_before_the_next_row() {
    for display in ["block", "table"] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=row><div id=column><div id=card></div></div></div><div id=next></div>",
            &format!(
                r#"html,body,div {{ display:block; margin:0 }}
            #row::after {{ content:""; display:{display}; clear:both }}
            #column {{ float:left; width:240px }}
            #card {{ float:left; width:120px; height:76px }}
            #next {{ height:20px }}"#
            ),
            600.0,
        );
        let rect = |selector| {
            layout
                .fragments
                .iter()
                .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
                .expect("box")
                .rect
        };
        assert_eq!(rect("#column").size.height, 76.0);
        assert_eq!(rect("#row").size.height, 76.0);
        assert_eq!(rect("#next").origin.y, 76.0);
    }
}

#[test]
fn generated_float_participates_in_the_same_flow_as_real_siblings() {
    let (output, _, layout) = pipeline(
        "<!doctype html><div id=row><div id=next></div></div>",
        r#"html,body,div {display:block; margin:0}
        #row::before {content:""; float:left; width:30px; height:44px}
        #next {clear:left; height:10px}"#,
        600.0,
    );
    let id = find(&output.dom, "#next");
    let rect = layout
        .fragments
        .iter()
        .find(|f| f.source == Some(id))
        .expect("next")
        .rect;
    assert_eq!(rect.origin.y, 44.0);
}

#[test]
fn fixed_163_columns_honor_body_min_width_and_float_containment() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=container><div id=area><div id=left></div><div id=right></div></div></div></body>",
        "html, body { display:block; margin:0 } body { min-width:1220px } #container { display:block; width:1200px; margin-left:auto; margin-right:auto } #area { display:block; overflow:hidden } #left { display:block; float:left; width:860px; height:20px } #right { display:block; float:right; width:300px; height:20px }",
        800.0,
    );
    let rect_for = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .map(|fragment| fragment.rect)
            .expect("163 layout fragment")
    };

    assert_eq!(rect_for("body").size.width, 1220.0);
    assert_eq!(rect_for("#container").origin.x, 10.0);
    assert_eq!(rect_for("#left").origin.x, 10.0);
    assert_eq!(rect_for("#right").origin.x, 910.0);
    assert_eq!(rect_for("#area").size.height, 20.0);
}

#[test]
fn inline_text_collapses_spaces_wraps_and_preserves_text_node_identity() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><p id='p'>hello    world世界</p></body>",
        "html, body, p { display:block; margin-left:0; margin-right:0 }",
        64.0,
    );
    let paragraph = find(&output.dom, "#p");
    let text = output.dom.children(paragraph).unwrap()[0];
    let fragments = layout
        .fragments
        .iter()
        .filter(|fragment| fragment.source == Some(text))
        .collect::<Vec<_>>();
    assert!(fragments.len() >= 2);
    let rendered = fragments
        .iter()
        .filter_map(|fragment| match &fragment.kind {
            FragmentKind::Text(text) => Some(text.text.as_str()),
            FragmentKind::Box(_) => None,
        })
        .collect::<String>();
    assert_eq!(rendered, "helloworld世界");
}

#[test]
fn ordinary_words_wrap_at_spaces_instead_of_splitting_to_fill_a_line() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><p id='p'>HOME belongs interface</p></body>",
        "html, body, p { display:block; margin-left:0; margin-right:0 }",
        80.0,
    );
    let paragraph = find(&output.dom, "#p");
    let text = output.dom.children(paragraph).unwrap()[0];
    let lines = layout
        .fragments
        .iter()
        .filter(|fragment| fragment.source == Some(text))
        .filter_map(|fragment| match &fragment.kind {
            FragmentKind::Text(text) => Some((text.text.as_str(), fragment.rect.origin.y)),
            FragmentKind::Box(_) => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(
        lines.iter().map(|(text, _)| *text).collect::<Vec<_>>(),
        ["HOME", "belongs", "interface"]
    );
    assert!(lines.windows(2).all(|lines| lines[0].1 < lines[1].1));
}

#[test]
fn an_overlong_word_overflows_its_line_because_no_break_opportunity_is_inside_it() {
    // CSS 2.1 §9.4.2: "if the inline box cannot be split (e.g. if the inline box
    // contains a single character, or language specific word breaking rules
    // disallow a break within the inline box, or if the inline box is affected
    // by a white-space value of nowrap or pre), then the inline box overflows
    // the line box." UAX #14 rule LB28 disallows a break between two Latin
    // letters, so a Latin word has no opportunity inside it. The alternative -
    // breaking between any two characters of a word that does not fit - is the
    // emergency mode UAX #14 §3 leaves "outside the scope of this
    // specification", and it is what `word-break: break-all` (CSS Text 3 §5.1)
    // asks for explicitly instead.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><p id='p'>abcdefgh</p></body>",
        "html, body, p { display:block; margin-left:0; margin-right:0 }",
        40.0,
    );
    let paragraph = find(&output.dom, "#p");
    let text = output.dom.children(paragraph).unwrap()[0];
    let fragments = layout
        .fragments
        .iter()
        .filter(|fragment| fragment.source == Some(text))
        .filter_map(|fragment| match &fragment.kind {
            FragmentKind::Text(text) => Some((text.text.as_str(), fragment.rect)),
            FragmentKind::Box(_) => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(fragments.len(), 1, "{fragments:?}");
    assert_eq!(fragments[0].0, "abcdefgh");
    // One line box, so one line, and the run is wider than the 40px it was given.
    assert_eq!(fragments[0].1.origin.y, 0.0, "{fragments:?}");
    assert!(fragments[0].1.size.width > 40.0, "{fragments:?}");
}

#[test]
fn nowrap_text_overflows_a_narrow_container_without_character_wrapping() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='narrow'><span id='label'>complex question</span></div></body>",
        "html, body, div { display:block; margin:0 } #narrow { width:20px } #label { display:inline; white-space:nowrap }",
        320.0,
    );
    let label = find(&output.dom, "#label");
    let text = output.dom.children(label).unwrap()[0];
    let fragments = layout
        .fragments
        .iter()
        .filter(|fragment| fragment.source == Some(text))
        .filter_map(|fragment| match &fragment.kind {
            FragmentKind::Text(text) => Some((text.text.as_str(), fragment.rect)),
            FragmentKind::Box(_) => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(fragments.len(), 1);
    assert_eq!(fragments[0].0, "complex question");
    assert_eq!(fragments[0].1.origin.y, 0.0);
    assert!(fragments[0].1.size.width > 20.0);
}

#[test]
fn inline_blocks_are_atomic_and_preserve_their_box_model_between_text() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><p id=row>start<a id=one><span>one</span><span id=inside>inner</span></a><a id=two>two</a>end</p></body>",
        "html, body, p { display:block; margin:0 } a { display:inline-block; width:40px; height:24px; padding-left:5px; padding-right:5px; border-left-width:2px; border-left-style:solid; border-right-width:2px; border-right-style:solid } #one { background-color:red } #two { background-color:blue }",
        320.0,
    );
    let one = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#one")))
        .expect("first atomic box");
    let two = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#two")))
        .expect("second atomic box");
    let FragmentKind::Box(one_geometry) = &one.kind else {
        panic!("expected atomic box fragment")
    };

    assert_eq!(
        one.rect.size,
        crate::PhysicalSize {
            width: 54.0,
            height: 24.0
        }
    );
    assert_eq!(one_geometry.content_rect.size.width, 40.0);
    assert_eq!(two.rect.origin.x, one.rect.right());
    assert_eq!(one.rect.origin.y, two.rect.origin.y);
    let inside_text = output.dom.children(find(&output.dom, "#inside")).unwrap()[0];
    let inside_fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(inside_text))
        .expect("second inline child text");
    assert_eq!(
        inside_fragment.rect.origin.y,
        one_geometry.content_rect.origin.y
    );
    assert!(inside_fragment.rect.origin.x > one_geometry.content_rect.origin.x);
    assert!(one.children.iter().any(|child| {
        matches!(
            layout.fragments.get(*child).map(|fragment| &fragment.kind),
            Some(FragmentKind::Box(_))
        )
    }));
}

#[test]
fn inline_block_wraps_as_one_unit_when_the_line_is_full() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><p>abcdefgh<a id=tile>inside</a></p></body>",
        "html, body, p { display:block; margin:0 } #tile { display:inline-block; width:60px; height:30px; padding-top:5px; padding-right:5px; padding-bottom:5px; padding-left:5px; border-top-width:1px; border-right-width:1px; border-bottom-width:1px; border-left-width:1px; border-top-style:solid; border-right-style:solid; border-bottom-style:solid; border-left-style:solid }",
        100.0,
    );
    let tile = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#tile")))
        .expect("atomic box");

    assert_eq!(tile.rect.origin.x, 0.0);
    assert_eq!(
        tile.rect.origin.y,
        LayoutOptions::default().default_line_height
    );
    assert_eq!(tile.rect.size.width, 72.0);
    assert_eq!(tile.rect.size.height, 42.0);
}

#[test]
fn table_auto_width_includes_a_fixed_width_block_descendant() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=box><table id=table><tr><td><div id=fixed>short</div></td></tr></table></div></body>",
        "html, body, div, table, tbody, tr, td { display:block; margin:0; padding:0 } #box { width:348px; display:block } #table { display:table; border-spacing:0 } tbody { display:table-row-group } tr { display:table-row } td { display:table-cell } #fixed { width:300px }",
        800.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .map_or_else(
                || panic!("no fragment for {selector}"),
                |fragment| fragment.rect,
            )
    };
    let table = rect("#table");
    let fixed = rect("#fixed");

    assert_eq!(fixed.size.width, 300.0);
    assert!(
        table.size.width >= 300.0,
        "the table grows to the fixed-width cell content: {table:?}"
    );
}

#[test]
fn inline_flex_fixed_width_child_contributes_its_width_to_the_container() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=chip><span id=icon></span><span id=label>abc医疗系统</span></div></body>",
        "html, body, div, span { margin:0 } #chip { display:inline-flex; align-items:center; font-size:14px; line-height:36px; padding:0 12px; height:36px } #icon { display:inline-block; width:14px; height:14px; margin-right:6px } #label { display:inline-block }",
        800.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .map_or_else(
                || panic!("no fragment for {selector}"),
                |fragment| fragment.rect,
            )
    };
    let chip = rect("#chip");
    let icon = rect("#icon");
    let label = rect("#label");

    assert_eq!(chip.size.height, 36.0);
    assert_eq!(icon.size.width, 14.0);
    assert!(
        label.origin.y < 36.0 && label.size.height <= 36.0,
        "the label stays on one line inside the chip: {label:?}"
    );
    assert!(
        chip.size.width >= 12.0 + 14.0 + 6.0 + label.size.width + 12.0 - 0.01,
        "the chip width includes padding, the fixed-width icon and its margin: {chip:?}"
    );
}

#[test]
fn inline_block_with_a_leading_float_keeps_its_label_beside_the_icon() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=chip><span id=icon></span><span id=label>HELLO</span></div></body>",
        "html, body, div, span { margin:0 } #chip { display:inline-block; font-size:13px; line-height:20px } #icon { float:left; width:18px; height:22px; margin-right:4px } #label { display:inline-block; font-size:14px; line-height:22px }",
        800.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .map_or_else(
                || panic!("no fragment for {selector}"),
                |fragment| fragment.rect,
            )
    };
    let chip = rect("#chip");
    let icon = rect("#icon");
    let label = rect("#label");

    assert_eq!(
        label.origin.y, icon.origin.y,
        "the label shares the float's line instead of wrapping under it"
    );
    assert!(
        label.origin.x >= icon.size.width + 4.0 - 0.01,
        "the label starts after the float's outer width: {label:?}"
    );
    assert_eq!(chip.size.height, 22.0, "the chip is one line tall, not two");
}

#[test]
fn inline_icon_title_and_badge_share_one_line() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><ul><li id=item><a id=title><i id=icon>^</i><span id=text>headline</span></a><span id=badge>hot</span></li></ul></body>",
        "html, body, ul, li { display:block; margin:0 } #item { width:369px; height:36px; clear:both; white-space:nowrap } #title { display:inline; float:left; max-width:284px; height:36px; line-height:36px } #icon { display:inline-block; width:18px; height:18px; line-height:18px } #text { font-size:16px; line-height:36px } #badge { display:inline-block; margin-left:6px; padding-left:2px; padding-right:2px; height:16px; line-height:16px; font-size:12px }",
        800.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .map(|fragment| fragment.rect)
    };

    let text = output.dom.children(find(&output.dom, "#text")).unwrap()[0];
    let text_rect = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(text))
        .map(|fragment| fragment.rect)
        .expect("headline text fragment");
    assert_eq!(rect("#title").unwrap().size.width, 82.0);
    assert_eq!(rect("#icon").unwrap().origin.x, 0.0);
    assert!(rect("#icon").unwrap().origin.y > 0.0);
    assert_eq!(text_rect.origin.x, 18.0);
    assert_eq!(text_rect.origin.y, 0.0);
    assert_eq!(rect("#badge").unwrap().origin.x, 88.0);
    // The badge follows a float, so its own line has no direct text run and
    // keeps the container's strut; only the icon inside the float's line is
    // baseline-aligned by the atomic-inline pass.
    assert_eq!(rect("#badge").unwrap().origin.y, 0.0);
}

#[test]
fn left_and_right_floats_share_a_row_but_following_normal_block_retains_its_box() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=left></div><div id=right></div><div id=middle></div></body>",
        "html, body, div { display:block; margin:0 } #left { float:left; width:60px; height:40px } #right { float:right; width:50px; height:30px } #middle { height:20px; background-color:red }",
        240.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("box fragment")
            .rect
    };

    assert_eq!(rect("#left"), PhysicalRect::new(0.0, 0.0, 60.0, 40.0));
    assert_eq!(rect("#right"), PhysicalRect::new(190.0, 0.0, 50.0, 30.0));
    assert_eq!(rect("#middle"), PhysicalRect::new(0.0, 0.0, 240.0, 20.0));
}

#[test]
fn inline_lines_avoid_a_float_and_restore_full_width_below_it() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=float></div>aaaaaaaaaa aaaaaaaaaa aaaaaaaaaaaaaaaa</body>",
        "html, body, div { display:block; margin:0 } #float { float:left; width:60px; height:38.4px }",
        160.0,
    );
    let text = output
        .dom
        .children(find(&output.dom, "body"))
        .unwrap()
        .iter()
        .copied()
        .find(|node| {
            matches!(
                output.dom.node(*node).map(render_dom::Node::kind),
                Some(render_dom::NodeKind::Text(_))
            )
        })
        .expect("body text node");
    let lines = layout
        .fragments
        .iter()
        .filter(|fragment| fragment.source == Some(text))
        .filter_map(|fragment| match &fragment.kind {
            FragmentKind::Text(text) => Some((text.text.as_str(), fragment.rect)),
            FragmentKind::Box(_) => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0].1.origin.x, 60.0);
    assert_eq!(lines[1].1.origin.x, 60.0);
    assert_eq!(lines[2].0, "aaaaaaaaaaaaaaaa");
    assert_eq!(lines[2].1.origin.x, 0.0);
    assert_eq!(lines[2].1.origin.y, 38.4);
    assert!(lines[2].1.size.width > 100.0);
}

#[test]
fn inline_line_advances_when_opposing_floats_leave_no_space() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=left></div><div id=right></div>word</body>",
        "html, body, div { display:block; margin:0 } #left { float:left; width:80px; height:40px } #right { float:right; width:80px; height:20px }",
        160.0,
    );
    let body = find(&output.dom, "body");
    let text = output
        .dom
        .children(body)
        .unwrap()
        .iter()
        .copied()
        .find(|node| {
            matches!(
                output.dom.node(*node).map(render_dom::Node::kind),
                Some(render_dom::NodeKind::Text(_))
            )
        })
        .expect("body text node");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(text))
        .expect("text fragment");

    assert_eq!(fragment.rect.origin.x, 80.0);
    assert_eq!(fragment.rect.origin.y, 20.0);
}

#[test]
fn sequential_percentage_floats_use_the_same_containing_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='parent'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>",
        "html,body,div { display:block; margin:0 } #parent { width:800px } #parent > div { width:33.3333%; height:20px; float:left }",
        800.0,
    );
    let width = 800.0 * 0.333_333;
    for (selector, index) in [("#a", 0.0), ("#b", 1.0), ("#c", 2.0)] {
        let rect = fragment(&layout, find(&output.dom, selector)).rect;
        assert!(
            (rect.size.width - width).abs() < 0.001,
            "{selector} {rect:?}"
        );
        assert!(
            (rect.origin.x - index * width).abs() < 0.001,
            "{selector} {rect:?}"
        );
        assert_eq!(rect.origin.y, 0.0, "{selector}");
    }
}

#[test]
fn float_percentage_edges_and_min_max_widths_use_full_containing_block() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='wrap'><div id='first'></div><div id='pct'></div><div id='clear'></div><div id='wide'></div><div id='min'></div><div id='max-clear'></div><div id='wide2'></div><div id='max'></div></div></body>",
        "html,body,div { display:block; margin:0; padding:0 } #wrap { width:300px } #first { float:left; width:120px; height:20px } #pct { float:left; width:50%; height:20px; box-sizing:border-box; margin:0 5%; padding:0 5%; border-left:2px solid; border-right:2px solid } #clear { clear:both; height:10px } #wide { float:left; width:160px; height:40px } #min { float:left; width:20%; min-width:50%; max-width:60%; height:20px } #max-clear { clear:both; height:10px } #wide2 { float:left; width:160px; height:40px } #max { float:right; width:90%; max-width:40%; height:20px }",
        300.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#pct"), PhysicalRect::new(135.0, 0.0, 150.0, 20.0));
    let FragmentKind::Box(geometry) = &fragment(&layout, find(&output.dom, "#pct")).kind else {
        panic!("expected float box")
    };
    assert_eq!(geometry.content_rect.size.width, 116.0);
    assert_eq!(geometry.padding.left, 15.0);
    assert_eq!(geometry.margin.right, 15.0);
    // A minimum that does not fit the remaining 140px band must move below
    // the earlier float instead of incorrectly shrinking its %-basis.
    assert_eq!(rect("#wide"), PhysicalRect::new(0.0, 30.0, 160.0, 40.0));
    assert_eq!(rect("#min"), PhysicalRect::new(0.0, 70.0, 150.0, 20.0));
    assert_eq!(rect("#wide2"), PhysicalRect::new(0.0, 100.0, 160.0, 40.0));
    assert_eq!(rect("#max"), PhysicalRect::new(180.0, 100.0, 120.0, 20.0));
}

#[test]
fn auto_width_float_sizes_from_containing_block_before_placement() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='parent'><div id='obstruction'></div><div id='auto'>aa aa aa aa aa aa aa aa aa aa</div></div></body>",
        "html,body,div { display:block; margin:0; padding:0 } #parent { width:200px } #obstruction { float:left; width:110px; height:50px } #auto { float:left; width:auto; margin:0 5%; padding:0 5%; font-size:10px; line-height:10px }",
        200.0,
    );
    let float = fragment(&layout, find(&output.dom, "#auto"));
    let FragmentKind::Box(geometry) = &float.kind else {
        panic!("expected float box")
    };
    // CSS 2.2 §10.3.5: the full 200px containing block supplies
    // 160px after the four 10px edges. The reference font's measured
    // max-content width is only 122.5px; use that actual smaller width,
    // then move below the obstruction rather than resizing to its band.
    // The original fixture's band-based sizing assertion contradicted
    // the standard. A separate fixed-advance fixture below checks the
    // 160px clamp against an independent real Chromium oracle.
    assert_eq!(float.rect.origin.x, 10.0);
    assert_eq!(float.rect.origin.y, 50.0);
    assert_eq!(float.rect.size.width, 142.5);
    assert_eq!(geometry.content_rect.size.width, 122.5);
    assert_eq!(geometry.margin.left, 10.0);
    assert_eq!(geometry.padding.left, 10.0);
}

#[test]
fn fixed_inline_advances_force_float_to_full_available_content_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=parent><div id=first></div><div id=auto><span></span> <span></span> <span></span> <span></span> <span></span></div></div></body>",
        "html,body,div { display:block; margin:0; padding:0 } #parent { width:200px; display:flow-root } #first { float:left; width:110px; height:50px } #auto { float:left; margin:0 5%; padding:0 5%; font:10px/10px monospace } #auto span { display:inline-block; width:40px; height:10px; vertical-align:top }",
        200.0,
    );
    let float = fragment(&layout, find(&output.dom, "#auto"));
    // Exact independent Chromium geometry, without relying on glyph
    // advances: five 40px boxes cannot fit 160px, but can wrap.
    assert_eq!(float.rect, PhysicalRect::new(10.0, 50.0, 180.0, 20.0));
    let FragmentKind::Box(geometry) = &float.kind else {
        panic!("expected float box");
    };
    assert_eq!(geometry.content_rect.size.width, 160.0);
    assert_eq!(geometry.margin.left, 10.0);
    assert_eq!(geometry.margin.right, 10.0);
    assert_eq!(geometry.padding.left, 10.0);
    assert_eq!(geometry.padding.right, 10.0);
}

#[test]
fn later_source_float_cannot_move_above_an_earlier_float_that_wrapped() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=parent><div id=first></div><div id=second></div><div id=third></div></div>",
        "html,body,div { display:block; margin:0; padding:0 } #parent { width:100px; display:flow-root } #first,#second,#third { float:right; height:20px } #first { width:70px } #second { width:50px } #third { width:20px }",
        100.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#first"), PhysicalRect::new(30.0, 0.0, 70.0, 20.0));
    assert_eq!(rect("#second"), PhysicalRect::new(50.0, 20.0, 50.0, 20.0));
    assert_eq!(rect("#third"), PhysicalRect::new(30.0, 20.0, 20.0, 20.0));
}

#[test]
fn float_tries_the_earliest_obstruction_bottom_before_taller_neighbors() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=parent><div id=short></div><div id=tall></div><div id=next></div></div>",
        "html,body,div { display:block; margin:0; padding:0 } #parent { width:100px; display:flow-root } #short {float:left; width:60px; height:10px} #tall {float:right; width:40px; height:40px} #next {float:left; width:50px; height:20px}",
        100.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#short"), PhysicalRect::new(0.0, 0.0, 60.0, 10.0));
    assert_eq!(rect("#tall"), PhysicalRect::new(60.0, 0.0, 40.0, 40.0));
    assert_eq!(rect("#next"), PhysicalRect::new(0.0, 10.0, 50.0, 20.0));
}

#[test]
fn clear_both_moves_below_floats_and_restores_the_full_containing_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=left></div><div id=right></div><div id=clear></div></body>",
        "html, body, div { display:block; margin:0 } #left { float:left; width:60px; height:40px } #right { float:right; width:50px; height:30px } #clear { clear:both; height:10px }",
        240.0,
    );
    let clear = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#clear")))
        .expect("cleared block");

    assert_eq!(clear.rect, PhysicalRect::new(0.0, 40.0, 240.0, 10.0));
}

#[test]
fn ordinary_auto_height_excludes_floats_but_flow_root_contains_them() {
    let (ordinary_output, _, ordinary) = pipeline(
        "<!doctype html><body><div id=container><div id=float></div></div></body>",
        "html, body, div { display:block; margin:0 } #float { float:left; width:50px; height:35px }",
        200.0,
    );
    let ordinary_container = ordinary
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&ordinary_output.dom, "#container")))
        .expect("ordinary container");
    assert_eq!(ordinary_container.rect.size.height, 0.0);

    let (flow_root_output, _, flow_root) = pipeline(
        "<!doctype html><body><div id=container><div id=float></div></div></body>",
        "html, body, div { display:block; margin:0 } #container { display:flow-root } #float { float:left; width:50px; height:35px }",
        200.0,
    );
    let flow_root_container = flow_root
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&flow_root_output.dom, "#container")))
        .expect("flow-root container");
    assert_eq!(flow_root_container.rect.size.height, 35.0);
}

#[test]
fn fragment_tree_is_bound_to_the_dynamic_dom_revision() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><main>dynamic</main></body>",
        "html, body, main { display:block }",
        320.0,
    );
    assert_eq!(layout.fragments.dom_revision, output.dom.revision());
    assert_eq!(layout.fragments.root().as_u32(), 0);
}

#[test]
fn collapsible_whitespace_between_blocks_does_not_create_line_boxes() {
    let (output, _, layout) = pipeline(
        "<!doctype html><html><head><title>x</title></head><body>\n  <main id='content'>content</main>\n</body></html>",
        "html, body, main { display:block; margin-top:0; margin-right:0; margin-bottom:0; margin-left:0 } head, title { display:none }",
        320.0,
    );
    let main = find(&output.dom, "#content");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(main))
        .expect("main box fragment");

    assert_eq!(fragment.rect.origin.y, 0.0);
}

#[test]
fn br_still_creates_a_line_when_collapsible_text_is_empty() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><p id='line'><br></p></body>",
        "html, body, p { display:block; margin-top:0; margin-right:0; margin-bottom:0; margin-left:0 }",
        320.0,
    );
    let paragraph = find(&output.dom, "#line");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(paragraph))
        .expect("paragraph box fragment");

    assert_eq!(
        fragment.rect.size.height,
        LayoutOptions::default().default_line_height
    );
}

#[test]
fn flex_margin_trim_runs_before_grow_and_shrink_distribution() {
    for width in [55, 170] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><main><div></div></main></body>",
            &format!(
                "html,body,div {{display:block;margin:0}} main {{display:flex;width:120px;margin-trim:inline}} div {{width:{width}px;flex:1 1 auto;margin-inline:15px;height:10px}}"
            ),
            300.0,
        );
        assert_eq!(
            fragment(&layout, find(&output.dom, "div")).rect,
            PhysicalRect::new(0.0, 0.0, 120.0, 10.0)
        );
    }
}

#[test]
fn flex_margin_trim_uses_each_line_edges_and_keeps_interior_spacing() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><main><div id='a'></div><div id='b'></div><div id='c'></div><div id='d'></div></main></body>",
        "html,body,div {display:block;margin:0} main {display:flex;width:100px;flex-wrap:wrap;margin-trim:block inline} div {width:40px;height:20px;margin:5px 10px}",
        300.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#a"), PhysicalRect::new(0.0, 0.0, 40.0, 20.0));
    assert_eq!(rect("#b"), PhysicalRect::new(60.0, 0.0, 40.0, 20.0));
    assert_eq!(rect("#c"), PhysicalRect::new(0.0, 30.0, 40.0, 20.0));
    assert_eq!(rect("#d"), PhysicalRect::new(60.0, 30.0, 40.0, 20.0));
}

#[test]
fn flex_margin_trim_respects_order_reverse_and_rtl() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><main><div id='a'></div><div id='b'></div></main></body>",
        "html,body,div {display:block;margin:0} main {display:flex;width:120px;direction:rtl;flex-direction:row-reverse;margin-trim:inline-start} div {width:30px;height:12px;margin-right:10px} #a {order:2;flex-grow:1}",
        300.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#b"), PhysicalRect::new(0.0, 0.0, 30.0, 12.0));
    assert_eq!(rect("#a"), PhysicalRect::new(40.0, 0.0, 80.0, 12.0));
}

#[test]
fn grid_margin_trim_preserves_inner_edges_and_uses_container_direction() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>",
        "html,body,div { display:block; margin:0 }
         #grid { display:grid; direction:rtl; width:120px; grid-template-columns:60px 60px;
                 grid-template-rows:40px 40px; margin-trim:block inline }
         #grid > div { direction:ltr; margin:5px 6px 7px 8px }
         #c { grid-column:span 2 }",
        120.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#a"), PhysicalRect::new(68.0, 0.0, 52.0, 33.0));
    assert_eq!(rect("#b"), PhysicalRect::new(0.0, 0.0, 54.0, 33.0));
    assert_eq!(rect("#c"), PhysicalRect::new(0.0, 45.0, 120.0, 35.0));
}

#[test]
fn explicit_grid_tracks_auto_place_items_with_gaps_and_box_model() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div><div id='c'></div><div id='d'></div></div></body>",
        "html, body, #grid, #a, #b, #c, #d { display:block; margin:0 } #grid { display:grid; width:400px; height:115px; grid-template-columns:100px 25% 1fr; grid-template-rows:50px 1fr; column-gap:10px; row-gap:5px } #b { margin-top:5px; margin-right:5px; margin-bottom:5px; margin-left:5px; padding-left:10px; padding-right:10px; border-left-width:5px; border-right-width:5px; border-left-style:solid; border-right-style:solid }",
        400.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    };
    assert_eq!(rect("#a"), PhysicalRect::new(0.0, 0.0, 100.0, 50.0));
    assert_eq!(rect("#b"), PhysicalRect::new(115.0, 5.0, 90.0, 40.0));
    assert_eq!(rect("#c"), PhysicalRect::new(220.0, 0.0, 180.0, 50.0));
    assert_eq!(rect("#d"), PhysicalRect::new(0.0, 55.0, 100.0, 60.0));

    let b = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#b")))
        .unwrap();
    let FragmentKind::Box(geometry) = &b.kind else {
        panic!("expected grid item box")
    };
    assert_eq!(geometry.content_rect.size.width, 60.0);
    assert_eq!(geometry.margin_rect().size.width, 100.0);
}

#[test]
fn grid_align_content_distributes_free_block_space_and_spanning_gaps() {
    // Two fixed rows plus a 10px gap leave 50px of definite free space.
    // A spanning item must cover the distributed extra gap, not just the
    // authored row-gap. Subsequent normal-flow content stays below the grid.
    for (align, first, second) in [
        ("start", 0.0, 30.0),
        ("end", 50.0, 80.0),
        ("center", 25.0, 55.0),
        ("space-between", 0.0, 80.0),
        ("space-around", 12.5, 67.5),
        ("space-evenly", 50.0 / 3.0, 30.0 + 100.0 / 3.0),
        ("stretch", 0.0, 30.0),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div><div id='span'></div></div><div id='next'></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0; padding:0 }} #grid {{ display:grid; width:50px; height:100px; grid-template-columns:25px 25px; grid-template-rows:20px 20px; row-gap:10px; align-content:{align} }} #a {{ grid-row:1; grid-column:1 }} #b {{ grid-row:2; grid-column:1 }} #span {{ grid-row:1/3; grid-column:2 }} #next {{ height:5px }}"
            ),
            100.0,
        );
        let rect = |selector| {
            layout
                .fragments
                .iter()
                .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
                .unwrap()
                .rect
        };
        let near = |actual: f32, expected: f32| {
            assert!(
                (actual - expected).abs() < 0.001,
                "{align}: {actual} != {expected}"
            );
        };
        near(rect("#a").origin.y, first);
        near(rect("#b").origin.y, second);
        near(rect("#span").origin.y, first);
        near(rect("#span").size.height, second - first + 20.0);
        near(rect("#a").size.height, 20.0);
        near(rect("#next").origin.y, 100.0);
    }
}

#[test]
fn grid_align_content_single_track_and_indefinite_height_use_correct_fallbacks() {
    for (height, align, y, next_y) in [
        ("100px", "space-between", 0.0, 100.0),
        ("100px", "space-around", 40.0, 100.0),
        ("100px", "space-evenly", 40.0, 100.0),
        ("auto", "end", 0.0, 20.0),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='grid'><div id='a'></div></div><div id='next'></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} #grid {{ display:grid; width:40px; height:{height}; grid-template-columns:40px; grid-template-rows:20px; align-content:{align} }} #next {{ height:5px }}"
            ),
            100.0,
        );
        let rect = |selector| {
            layout
                .fragments
                .iter()
                .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
                .unwrap()
                .rect
        };
        assert_eq!(rect("#a").origin.y, y, "{height} {align}");
        assert_eq!(rect("#next").origin.y, next_y, "{height} {align}");
    }
}

#[test]
fn a_fixed_width_box_keeps_its_specified_margins_when_it_fits() {
    // §10.3.7 only solves the margin equation by adjusting a margin when the
    // values are over-constrained. A box narrower than its containing block
    // sits at its start margin with the rest of the block empty, so the used
    // margins are the specified ones and the margin box is the border box.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='page'>\
           <div id='narrow'></div><div id='wide'></div></div></body>",
        "html, body, div { display:block; margin:0 } #page { width: 400px }\
         #narrow { width: 50px; height: 10px } #wide { width: 500px; height: 10px }",
        800.0,
    );
    let dom = &output.dom;
    let geometry = |selector: &str| match &fragment(&layout, find(dom, selector)).kind {
        FragmentKind::Box(geometry) => geometry.clone(),
        other @ FragmentKind::Text(_) => panic!("{selector} is {other:?}"),
    };
    let narrow = geometry("#narrow");
    assert_eq!(narrow.margin, EdgeSizes::default());
    assert_eq!(narrow.content_rect.size.width, 50.0);
    assert_eq!(narrow.margin_rect().size.width, 50.0);
    // The over-constrained sibling still solves the equation, so its margin box
    // is the border box and the box overflows to the right.
    let wide = geometry("#wide");
    assert_eq!(wide.content_rect.size.width, 500.0);
    assert_eq!(wide.margin.right, -100.0);
    assert_eq!(wide.margin_rect().size.width, 400.0);
}

#[test]
fn auto_fit_minmax_grid_responds_to_available_inline_size() {
    let html = "<!doctype html><body><div id='grid'><div id='a'></div><div></div><div></div><div></div><div id='e'></div></div></body>";
    let css = "html, body, #grid, #grid > div { display:block; margin:0 } #grid { display:grid; grid-template-columns:repeat(auto-fit, minmax(140px, 1fr)); gap:10px } #grid > div { height:20px }";
    let (wide_output, _, wide) = pipeline(html, css, 620.0);
    let wide_a = wide
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&wide_output.dom, "#a")))
        .unwrap();
    let wide_e = wide
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&wide_output.dom, "#e")))
        .unwrap();
    assert_eq!(wide_a.rect.size.width, 147.5);
    assert_eq!(wide_e.rect.origin.y, 30.0);

    let (narrow_output, _, narrow) = pipeline(html, css, 320.0);
    let narrow_a = narrow
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&narrow_output.dom, "#a")))
        .unwrap();
    let narrow_e = narrow
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&narrow_output.dom, "#e")))
        .unwrap();
    assert_eq!(narrow_a.rect.size.width, 155.0);
    assert_eq!(narrow_e.rect.origin.y, 60.0);
}

#[test]
fn auto_fit_sparse_explicit_lines_and_spans_keep_only_occupied_tracks() {
    // Seven explicit tracks fit before placement. Negative lines resolve
    // against all seven, even though only three tracks remain noncollapsed.
    for (direction, a_x, b_x, fill_a, fill_b) in [
        ("ltr", 30.0, 150.0, 30.0, 180.0),
        ("rtl", 90.0, 30.0, 120.0, 0.0),
    ] {
        for (kind, a_x, b_x, a_width) in [
            ("auto-fit", a_x, b_x, 80.0),
            ("auto-fill", fill_a, fill_b, 50.0),
        ] {
            let (output, _, layout) = pipeline(
                "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div></div></body>",
                &format!(
                    "html,body,div {{ display:block; margin:0 }} #grid {{ display:grid; width:200px; direction:{direction}; grid-template-columns:repeat({kind},20px); column-gap:10px; grid-template-rows:20px; justify-content:space-evenly }} #a {{ grid-column:2 / 4 }} #b {{ grid-column:-2 / -1 }}"
                ),
                200.0,
            );
            let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
            assert_eq!(
                rect("#a"),
                PhysicalRect::new(a_x, 0.0, a_width, 20.0),
                "{direction} {kind}"
            );
            assert_eq!(
                rect("#b"),
                PhysicalRect::new(b_x, 0.0, 20.0, 20.0),
                "{direction} {kind}"
            );
        }
    }
}

#[test]
fn auto_fit_minmax_sparse_cards_expand_with_gutter_and_negative_lines() {
    let html =
        "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div></div></body>";
    let css = "html,body,div { display:block; margin:0 } #grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(140px,1fr)); gap:10px } #grid > div { height:20px } #a { grid-column:1 } #b { grid-column:-2 }";
    for (width, card, right) in [(620.0, 305.0, 315.0), (320.0, 155.0, 165.0)] {
        let (output, _, layout) = pipeline(html, css, width);
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(rect("#a"), PhysicalRect::new(0.0, 0.0, card, 20.0));
        assert_eq!(rect("#b"), PhysicalRect::new(right, 0.0, card, 20.0));
    }
}

#[test]
fn auto_fit_preserves_sparse_explicit_rows_and_implicit_tracks() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div></div></body>",
        "html,body,div { display:block; margin:0 } #grid { display:grid; width:200px; height:200px; grid-template-columns:repeat(auto-fit,25px); grid-template-rows:repeat(auto-fit,25px); align-content:space-evenly; justify-content:space-evenly } #a { grid-row:2; grid-column:3 } #b { grid-row:3; grid-column:4 }",
        200.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#a"), PhysicalRect::new(50.0, 50.0, 25.0, 25.0));
    assert_eq!(rect("#b"), PhysicalRect::new(125.0, 125.0, 25.0, 25.0));

    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div></div></body>",
        "html,body,div { display:block; margin:0 } #grid { display:grid; width:200px; grid-template-columns:repeat(auto-fit,30px); grid-auto-columns:40px; grid-template-rows:20px; column-gap:5px } #a { grid-column:3 } #b { grid-column:7 }",
        200.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    // Five tracks fit explicitly, so columns six and seven are implicit:
    // column six still takes up space even though it is empty.
    assert_eq!(rect("#a"), PhysicalRect::new(0.0, 0.0, 30.0, 20.0));
    assert_eq!(rect("#b"), PhysicalRect::new(80.0, 0.0, 40.0, 20.0));
}

#[test]
fn grid_auto_fit_maximum_auto_stretches_only_occupied_rows_and_columns() {
    for (alignment, direction, a, b) in [
        (
            "normal",
            "ltr",
            PhysicalRect::new(0.0, 0.0, 95.0, 65.0),
            PhysicalRect::new(105.0, 75.0, 95.0, 65.0),
        ),
        (
            "stretch",
            "ltr",
            PhysicalRect::new(0.0, 0.0, 95.0, 65.0),
            PhysicalRect::new(105.0, 75.0, 95.0, 65.0),
        ),
        (
            "normal",
            "rtl",
            PhysicalRect::new(105.0, 0.0, 95.0, 65.0),
            PhysicalRect::new(0.0, 75.0, 95.0, 65.0),
        ),
        (
            "start",
            "ltr",
            PhysicalRect::new(0.0, 0.0, 25.0, 25.0),
            PhysicalRect::new(35.0, 35.0, 25.0, 25.0),
        ),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} #grid {{ display:grid; width:200px; height:140px; grid-template-columns:repeat(auto-fit,minmax(25px,auto)); grid-template-rows:repeat(auto-fit,minmax(25px,auto)); gap:10px; justify-content:{alignment}; align-content:{alignment}; direction:{direction} }} #a {{ grid-column:3; grid-row:2 }} #b {{ grid-column:4; grid-row:3 }}"
            ),
            200.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(rect("#a"), a, "{alignment} {direction}");
        assert_eq!(rect("#b"), b, "{alignment} {direction}");
    }
}

#[test]
fn grid_default_normal_stretches_auto_maxima_but_not_fixed_or_fractional_tracks() {
    for (template, a, c) in [
        (
            "minmax(30px,auto) 50px minmax(60px,auto)",
            [0.0, 100.0],
            [170.0, 130.0],
        ),
        (
            "minmax(30px,auto) 50px minmax(60px,1fr)",
            [0.0, 30.0],
            [100.0, 200.0],
        ),
        ("30px 50px 60px", [0.0, 30.0], [100.0, 60.0]),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} #grid {{ display:grid; width:300px; height:40px; grid-template-columns:{template}; grid-template-rows:40px; gap:10px }}"
            ),
            300.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(
            rect("#a"),
            PhysicalRect::new(a[0], 0.0, a[1], 40.0),
            "{template}"
        );
        assert_eq!(
            rect("#b"),
            PhysicalRect::new(a[1] + 10.0, 0.0, 50.0, 40.0),
            "{template}"
        );
        assert_eq!(
            rect("#c"),
            PhysicalRect::new(c[0], 0.0, c[1], 40.0),
            "{template}"
        );
    }
}

#[test]
fn grid_default_implicit_auto_rows_stretch_only_with_definite_height() {
    for (height, item_height, a_h, c_y) in
        [("100px", "auto", 45.0, 55.0), ("auto", "20px", 20.0, 30.0)]
    {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} #grid {{ display:grid; width:200px; height:{height}; grid-template-columns:1fr 1fr; gap:10px }} #grid > div {{ height:{item_height} }}"
            ),
            200.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(
            rect("#a"),
            PhysicalRect::new(0.0, 0.0, 95.0, a_h),
            "{height}"
        );
        assert_eq!(
            rect("#b"),
            PhysicalRect::new(105.0, 0.0, 95.0, a_h),
            "{height}"
        );
        assert_eq!(
            rect("#c"),
            PhysicalRect::new(0.0, c_y, 95.0, a_h),
            "{height}"
        );
    }
}

#[test]
fn flex_justify_stretch_falls_back_to_main_start_without_growing_fixed_items() {
    for (direction, a, b) in [("row", 0.0, 40.0), ("row-reverse", 170.0, 130.0)] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='flex'><div id='a'></div><div id='b'></div></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} #flex {{ display:flex; width:200px; height:20px; flex-direction:{direction}; justify-content:stretch; gap:10px }} #flex > div {{ flex:0 0 30px }}"
            ),
            200.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(
            rect("#a"),
            PhysicalRect::new(a, 0.0, 30.0, 20.0),
            "{direction}"
        );
        assert_eq!(
            rect("#b"),
            PhysicalRect::new(b, 0.0, 30.0, 20.0),
            "{direction}"
        );
    }
}

#[test]
fn isolated_inline_grid_preserves_its_grid_formatting_context() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><span id='a'></span><span id='b'></span></div></body>",
        "html, body { display:block; margin:0 } #grid { display:inline-grid; width:200px; grid-template-columns:1fr 1fr } #grid > span { display:inline; height:10px }",
        300.0,
    );
    let a = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#a")))
        .unwrap();
    let b = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#b")))
        .unwrap();
    assert_eq!(a.rect, PhysicalRect::new(0.0, 0.0, 100.0, 10.0));
    assert_eq!(b.rect, PhysicalRect::new(100.0, 0.0, 100.0, 10.0));
}

#[test]
fn class_mutation_rebuilds_grid_geometry_for_the_new_dom_revision() {
    let mut output = parse_document(
        "<!doctype html><body><div id='grid' class='two'><div id='a'></div><div id='b'></div></div></body>",
    );
    let sheet = parse_stylesheet(
        "html, body, #grid, #a, #b { display:block; margin:0 } #grid { display:grid; width:200px } #grid.two { grid-template-columns:1fr 1fr } #grid.one { grid-template-columns:1fr } #a, #b { height:20px }",
    );
    let render = |dom: &render_dom::Dom| {
        let styles = compute_document_styles(
            dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(dom, &styles, &FormattingLimits::default());
        layout_formatting_tree(
            dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        )
    };
    let grid = find(&output.dom, "#grid");
    let b = find(&output.dom, "#b");
    let before = render(&output.dom);
    let before_rect = before
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(b))
        .unwrap()
        .rect;

    output.dom.set_attribute(grid, "class", "one").unwrap();
    let after = render(&output.dom);
    let after_rect = after
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(b))
        .unwrap()
        .rect;
    assert_eq!(after.fragments.dom_revision, output.dom.revision());
    assert!(before_rect.origin.x > after_rect.origin.x);
    assert!(after_rect.origin.y > before_rect.origin.y);
}

#[test]
fn grid_track_limit_fails_closed_before_item_fragment_allocation() {
    let output = parse_document(
        "<!doctype html><body><div id='grid'><div id='a'></div><div></div><div></div><div></div></div></body>",
    );
    let sheet = parse_stylesheet(
        "html, body, #grid, #grid > div { display:block; margin:0 } #grid { display:grid; grid-template-columns:repeat(4, 1fr) }",
    );
    let styles = compute_document_styles(
        &output.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let layout = layout_formatting_tree(
        &output.dom,
        &formatting,
        &styles,
        LayoutOptions {
            limits: LayoutLimits {
                max_grid_tracks: 4,
                ..LayoutLimits::default()
            },
            ..LayoutOptions::default()
        },
        &SimpleTextMeasurer,
    );
    assert!(
        layout
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == LayoutDiagnosticCode::GridTrackLimit)
    );
    assert!(
        layout
            .fragments
            .iter()
            .all(|fragment| fragment.source != Some(find(&output.dom, "#a")))
    );
}

#[test]
fn single_line_row_honors_order_gap_justification_and_cross_axis_alignment() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='flex'><span id='a'>A</span><span id='b'>B</span><span id='c'>C</span></div></body>",
        "html, body { display:block; margin:0 } #flex { display:flex; width:500px; height:100px; gap:20px; justify-content:center; align-items:center } #flex > span { width:100px; height:20px } #b { order:-1 }",
        500.0,
    );
    let a = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#a")))
        .unwrap();
    let b = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#b")))
        .unwrap();
    let c = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#c")))
        .unwrap();

    assert_eq!(b.rect, PhysicalRect::new(80.0, 40.0, 100.0, 20.0));
    assert_eq!(a.rect, PhysicalRect::new(200.0, 40.0, 100.0, 20.0));
    assert_eq!(c.rect, PhysicalRect::new(320.0, 40.0, 100.0, 20.0));
}

#[test]
fn flex_intrinsic_height_applies_max_height_before_it_sizes_the_container() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='flex'><div id='item'>\
           <div id='hidden'><div style='height:100px'></div></div>\
           <div id='visible'>VISIBLE</div>\
         </div><div id='snippet'>SNIPPET</div></div></body>",
        "html, body { display:block; margin:0 } \
         #flex { display:flex; flex-direction:column } \
         #item { flex:1 1 100% } \
         #hidden { max-height:0; overflow:hidden } \
         #visible, #snippet { height:20px }",
        400.0,
    );
    let flex = fragment(&layout, find(&output.dom, "#flex"));
    let item = fragment(&layout, find(&output.dom, "#item"));
    assert_eq!(flex.rect.size.height, 40.0);
    assert_eq!(item.rect.size.height, 20.0);
}

#[test]
fn column_flex_percentage_basis_includes_child_vertical_padding() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='column'>\
           <div id='titleblock'>\
             <div class='title'>TITLE</div><div class='site'>SITE</div>\
           </div>\
           <div id='snippet'>SNIPPET</div>\
         </div></body>",
        "html, body { display:block; margin:0 } \
         #column { display:flex; flex-direction:column } \
         #titleblock { flex:1 1 100% } \
         .title { height:28px; padding-top:10px } \
         .site { height:38px } \
         #snippet { height:44px }",
        400.0,
    );
    let titleblock = fragment(&layout, find(&output.dom, "#titleblock"));
    let column = fragment(&layout, find(&output.dom, "#column"));
    assert_eq!(titleblock.rect.size.height, 76.0);
    assert_eq!(column.rect.size.height, 120.0);
}

#[test]
fn row_flex_intrinsic_height_is_the_tallest_child_not_the_sum() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='column'>\
           <div id='row'>\
             <div class='chip'></div><div class='chip'></div>\
             <div class='chip'></div><div class='chip'></div>\
           </div>\
           <div id='snippet'></div>\
         </div></body>",
        "html, body { display:block; margin:0 } \
         #column { display:flex; flex-direction:column } \
         #row { display:flex; flex:1 1 100%; gap:6px; padding-bottom:12px } \
         .chip { height:36px; width:50px } \
         #snippet { height:20px }",
        400.0,
    );
    let row = fragment(&layout, find(&output.dom, "#row"));
    let column = fragment(&layout, find(&output.dom, "#column"));
    // The row's content height is one 36px line plus 12px padding, not four
    // 36px items stacked into 156.
    assert_eq!(row.rect.size.height, 48.0);
    assert_eq!(column.rect.size.height, 68.0);
}

#[test]
fn flex_grow_and_shrink_distribute_content_box_space_with_gap() {
    let (output, _, grown) = pipeline(
        "<!doctype html><body><div id='flex'><div id='a'></div><div id='b'></div></div></body>",
        "html, body, #a, #b { display:block; margin:0 } #flex { display:flex; width:300px; gap:20px } #a, #b { flex-basis:100px } #a { flex-grow:1 } #b { flex-grow:2 }",
        300.0,
    );
    let a = grown
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#a")))
        .unwrap();
    let b = grown
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#b")))
        .unwrap();
    assert!((a.rect.size.width - 126.666_67).abs() < 0.001);
    assert!((b.rect.size.width - 153.333_33).abs() < 0.001);
    assert!((b.rect.origin.x - 146.666_67).abs() < 0.001);

    let (output, _, shrunk) = pipeline(
        "<!doctype html><body><div id='flex'><div id='a'></div><div id='b'></div></div></body>",
        "html, body, #a, #b { display:block; margin:0 } #flex { display:flex; width:150px; gap:10px } #a, #b { flex-basis:100px; flex-shrink:1 }",
        150.0,
    );
    let widths = ["#a", "#b"].map(|selector| {
        shrunk
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
            .size
            .width
    });
    assert_eq!(widths, [70.0, 70.0]);
}

#[test]
fn wrapped_flex_rows_keep_card_width_and_create_new_lines() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='cards'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>",
        "html, body, #a, #b, #c { display:block; margin:0 } #cards { display:flex; flex-flow:row wrap; width:200px; column-gap:10px; row-gap:8px } #a, #b, #c { flex:0 0 90px; height:20px }",
        200.0,
    );
    let rects = ["#a", "#b", "#c"].map(|selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    });
    assert_eq!(rects[0], PhysicalRect::new(0.0, 0.0, 90.0, 20.0));
    assert_eq!(rects[1], PhysicalRect::new(100.0, 0.0, 90.0, 20.0));
    assert_eq!(rects[2], PhysicalRect::new(0.0, 28.0, 90.0, 20.0));
    let cards = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#cards")))
        .unwrap();
    assert_eq!(cards.rect.size.height, 48.0);
}

#[test]
fn wrapped_flex_rows_distribute_growth_per_line() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='cards'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>",
        "html, body, #a, #b, #c { display:block; margin:0 } #cards { display:flex; flex-wrap:wrap; width:200px; gap:10px } #a, #b, #c { flex:1 0 90px; height:20px }",
        200.0,
    );
    let rects = ["#a", "#b", "#c"].map(|selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    });
    assert_eq!(rects[0], PhysicalRect::new(0.0, 0.0, 95.0, 20.0));
    assert_eq!(rects[1], PhysicalRect::new(105.0, 0.0, 95.0, 20.0));
    assert_eq!(rects[2], PhysicalRect::new(0.0, 30.0, 200.0, 20.0));
}

#[test]
fn flex_wrap_uses_max_hypothetical_size_before_distributing_each_line() {
    let markup = "<!doctype html><div id='cards'><div id='a'></div><div id='b'></div><div id='c'></div><div id='d'></div></div>";
    let common = "html,body,div {display:block;margin:0} #cards {display:flex;flex-wrap:wrap;width:600px;align-content:flex-start} #a {flex:1 1 600px;max-width:300px;height:10px} #b,#c,#d {flex:1 1 auto;width:100px;height:10px}";
    for (extra, expected) in [
        (
            "",
            [
                PhysicalRect::new(0.0, 0.0, 300.0, 10.0),
                PhysicalRect::new(300.0, 0.0, 100.0, 10.0),
                PhysicalRect::new(400.0, 0.0, 100.0, 10.0),
                PhysicalRect::new(500.0, 0.0, 100.0, 10.0),
            ],
        ),
        (
            "#a {padding-left:10px}",
            [
                PhysicalRect::new(0.0, 0.0, 310.0, 10.0),
                PhysicalRect::new(310.0, 0.0, 145.0, 10.0),
                PhysicalRect::new(455.0, 0.0, 145.0, 10.0),
                PhysicalRect::new(0.0, 10.0, 600.0, 10.0),
            ],
        ),
        (
            "#a {border-left:10px solid}",
            [
                PhysicalRect::new(0.0, 0.0, 310.0, 10.0),
                PhysicalRect::new(310.0, 0.0, 145.0, 10.0),
                PhysicalRect::new(455.0, 0.0, 145.0, 10.0),
                PhysicalRect::new(0.0, 10.0, 600.0, 10.0),
            ],
        ),
        (
            "#a {margin-left:10px}",
            [
                PhysicalRect::new(10.0, 0.0, 300.0, 10.0),
                PhysicalRect::new(310.0, 0.0, 145.0, 10.0),
                PhysicalRect::new(455.0, 0.0, 145.0, 10.0),
                PhysicalRect::new(0.0, 10.0, 600.0, 10.0),
            ],
        ),
        (
            "#a {box-sizing:border-box;padding-left:10px}",
            [
                PhysicalRect::new(0.0, 0.0, 300.0, 10.0),
                PhysicalRect::new(300.0, 0.0, 100.0, 10.0),
                PhysicalRect::new(400.0, 0.0, 100.0, 10.0),
                PhysicalRect::new(500.0, 0.0, 100.0, 10.0),
            ],
        ),
    ] {
        let (output, _, layout) = pipeline(markup, &format!("{common} {extra}"), 600.0);
        let actual = ["#a", "#b", "#c", "#d"].map(|selector| {
            let id = find(&output.dom, selector);
            let item = layout
                .fragments
                .reachable_fragments()
                .find(|fragment| fragment.source == Some(id))
                .unwrap();
            match &item.kind {
                FragmentKind::Box(geometry) => geometry.border_rect(),
                FragmentKind::Text(_) => panic!("expected box"),
            }
        });
        assert_eq!(actual, expected, "{extra}");
    }
}

#[test]
fn flex_freezes_max_violations_and_scales_shrink_by_inner_basis() {
    let markup = "<!doctype html><div id='cards'><div id='a'></div><div id='b'></div></div>";
    for (css, expected) in [
        (
            "#cards{width:300px} #a{flex:1 0 50px;max-width:80px} #b{flex:1 0 50px}",
            [
                PhysicalRect::new(0.0, 0.0, 80.0, 10.0),
                PhysicalRect::new(80.0, 0.0, 220.0, 10.0),
            ],
        ),
        (
            "#cards{width:150px} #a{flex:0 1 100px;padding-left:20px} #b{flex:0 1 100px}",
            [
                PhysicalRect::new(0.0, 0.0, 85.0, 10.0),
                PhysicalRect::new(85.0, 0.0, 65.0, 10.0),
            ],
        ),
        (
            "#cards{width:150px} #a{flex:0 1 100px;min-width:90px} #b{flex:0 1 100px}",
            [
                PhysicalRect::new(0.0, 0.0, 90.0, 10.0),
                PhysicalRect::new(90.0, 0.0, 60.0, 10.0),
            ],
        ),
    ] {
        let (output, _, layout) = pipeline(
            markup,
            &format!(
                "html,body,div{{display:block;margin:0}} #cards{{display:flex;align-items:flex-start}} #a,#b{{height:10px}} {css}"
            ),
            300.0,
        );
        let actual = ["#a", "#b"].map(|selector| {
            let id = find(&output.dom, selector);
            let item = layout
                .fragments
                .reachable_fragments()
                .find(|fragment| fragment.source == Some(id))
                .unwrap();
            match &item.kind {
                FragmentKind::Box(geometry) => geometry.border_rect(),
                FragmentKind::Text(_) => panic!("expected box"),
            }
        });
        assert_eq!(actual, expected, "{css}");
    }
}

#[test]
fn wrapping_uses_item_minimum_when_flex_basis_is_zero() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='cards'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>",
        "html, body, #a, #b, #c { display:block; margin:0 } #cards { display:flex; flex-wrap:wrap; width:200px; gap:10px } #a, #b, #c { flex:1 0 0; min-width:90px; height:20px }",
        200.0,
    );
    let c = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#c")))
        .unwrap();
    assert_eq!(c.rect.origin.y, 30.0);
}

#[test]
fn align_self_overrides_flex_container_cross_alignment() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='row'><div id='a'></div><div id='b'></div></div></body>",
        "html, body, #a, #b { display:block; margin:0 } #row { display:flex; width:200px; height:100px; align-items:center } #a, #b { flex:0 0 50px; height:20px } #b { align-self:flex-end }",
        200.0,
    );
    let a = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#a")))
        .unwrap();
    let b = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#b")))
        .unwrap();
    assert_eq!(a.rect.origin.y, 40.0);
    assert_eq!(b.rect.origin.y, 80.0);
}

#[test]
fn wrapped_flex_align_content_and_reverse_control_line_positions() {
    let html = "<!doctype html><body><div id='cards'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>";
    let common = "html, body, #a, #b, #c { display:block; margin:0 } #cards { display:flex; flex-wrap:wrap; width:200px; height:100px; column-gap:10px; row-gap:10px; align-content:space-between } #a, #b, #c { flex:0 0 90px; height:20px }";
    let (output, _, layout) = pipeline(html, common, 200.0);
    let a = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#a")))
        .unwrap();
    let c = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#c")))
        .unwrap();
    assert_eq!((a.rect.origin.y, c.rect.origin.y), (0.0, 80.0));

    let reversed = common.replace("flex-wrap:wrap", "flex-wrap:wrap-reverse");
    let (output, _, layout) = pipeline(html, &reversed, 200.0);
    let a = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#a")))
        .unwrap();
    let c = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#c")))
        .unwrap();
    assert_eq!((a.rect.origin.y, c.rect.origin.y), (80.0, 0.0));
}

// A flex item's specified width is an outer size under `box-sizing:
// border-box`. The intrinsic-size path used to treat it as a content size and
// then add padding and border again, so a 100px item with 10px padding and a
// 5px border was 130px wide and pushed its next sibling 130px along the line.
#[test]
fn border_box_width_is_the_outer_width_of_a_flex_item() {
    let html =
        "<!doctype html><body><div id='row'><div id='a'></div><div id='b'></div></div></body>";
    let css = "html, body, #row, #a, #b { display:block; margin:0 } \
               #row { display:flex; width:400px; height:40px } \
               #a, #b { width:100px; height:30px; box-sizing:border-box; \
                        padding:10px; border:5px solid }";
    let (output, _, layout) = pipeline(html, css, 400.0);
    let a = fragment(&layout, find(&output.dom, "#a"));
    let b = fragment(&layout, find(&output.dom, "#b"));
    let FragmentKind::Box(a_geometry) = &a.kind else {
        panic!("expected a box fragment");
    };
    assert_eq!(a.rect.size.width, 100.0);
    assert_eq!(a_geometry.content_rect.size.width, 70.0);
    assert_eq!(a_geometry.padding.left, 10.0);
    assert_eq!(a_geometry.border.left, 5.0);
    assert_eq!(b.rect.origin.x, 100.0);
}

#[test]
fn conflicting_width_constraints_use_the_minimum_in_both_sizing_boxes() {
    for (sizing, border_width) in [("border-box", 60.0), ("content-box", 84.0)] {
        let css = format!(
            "html, body, div {{ display:block; margin:0 }} #box {{ width:20px; min-width:60px; max-width:40px; box-sizing:{sizing}; padding:10px; border:2px solid }}"
        );
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='box'></div></body>",
            &css,
            200.0,
        );
        assert_eq!(
            fragment(&layout, find(&output.dom, "#box")).rect.size.width,
            border_width
        );
    }
}

#[test]
fn flex_row_definite_minimum_respects_border_box_and_margin_box_floor() {
    let html =
        "<!doctype html><body><div id='row'><div id='a'></div><div id='b'></div></div></body>";
    for (box_sizing, minimum, expected) in [
        ("border-box", 30, 30.0),
        ("content-box", 30, 50.0),
        // A border box cannot become smaller than its actual edges.
        ("border-box", 10, 20.0),
    ] {
        let css = format!(
            "html, body, div {{ display:block; margin:0 }} #row {{ display:flex; width:200px }} \
             #a {{ flex:0 0 10px; min-width:{minimum}px; max-width:20px; box-sizing:{box_sizing}; padding-left:5px; padding-right:5px; border-left:5px solid; border-right:5px solid; height:20px }} \
             #b {{ flex:0 0 10px; height:20px }}"
        );
        let (output, _, layout) = pipeline(html, &css, 200.0);
        let rect = |selector| {
            let source = find(&output.dom, selector);
            layout
                .fragments
                .reachable_fragments()
                .find(|f| f.source == Some(source))
                .unwrap()
                .rect
        };
        assert_eq!(
            rect("#a").size.width,
            expected,
            "{box_sizing} min={minimum}"
        );
        assert_eq!(
            rect("#b").origin.x,
            expected,
            "next item cannot advance twice for border/padding ({box_sizing} min={minimum})"
        );
    }
}

#[test]
fn flex_column_border_box_minimum_uses_inline_basis_for_vertical_percentage_padding() {
    let html =
        "<!doctype html><body><div id='col'><div id='a'></div><div id='b'></div></div></body>";
    let css = "html, body, div { display:block; margin:0 } #col { display:flex; flex-direction:column; width:100px; height:200px }         #a { flex:0 0 auto; height:10px; min-height:50px; box-sizing:border-box; padding-top:10%; padding-bottom:10%; border:2px solid }         #b { flex:0 0 10px; width:10px }";
    let (output, _, layout) = pipeline(html, css, 100.0);
    let rect = |selector| {
        let source = find(&output.dom, selector);
        layout
            .fragments
            .reachable_fragments()
            .find(|f| f.source == Some(source))
            .unwrap()
            .rect
    };
    assert_eq!(rect("#a").size.height, 50.0);
    assert_eq!(rect("#b").origin.y, 50.0);
}

#[test]
fn flex_wrapping_uses_border_box_minimum_without_double_counting_edges() {
    let html = "<!doctype html><body><div id='container'><div id='a'></div><div id='b'></div></div></body>";
    for column in [false, true] {
        let css = if column {
            "html,body,div {display:block;margin:0} #container {display:flex; flex-flow:column wrap; width:100px;height:60px;align-content:flex-start} #a,#b {flex:0 0 10px; min-height:30px; box-sizing:border-box; padding-top:5px; padding-bottom:5px; border-top:5px solid; border-bottom:5px solid; width:10px}"
        } else {
            "html,body,div {display:block;margin:0} #container {display:flex; flex-flow:row wrap; width:60px;align-content:flex-start} #a,#b {flex:0 0 10px; min-width:30px; box-sizing:border-box; padding-left:5px; padding-right:5px; border-left:5px solid; border-right:5px solid; height:10px}"
        };
        let (output, _, layout) = pipeline(html, css, 100.0);
        let rect = |selector| {
            let source = find(&output.dom, selector);
            layout
                .fragments
                .reachable_fragments()
                .find(|f| f.source == Some(source))
                .unwrap()
                .rect
        };
        let a = rect("#a");
        let b = rect("#b");
        if column {
            assert_eq!((a.size.height, b.size.height), (30.0, 30.0));
            assert_eq!((b.origin.x, b.origin.y), (a.origin.x, a.origin.y + 30.0));
        } else {
            assert_eq!((a.size.width, b.size.width), (30.0, 30.0));
            assert_eq!((b.origin.x, b.origin.y), (a.origin.x + 30.0, a.origin.y));
        }
    }
}

#[test]
fn definite_height_wrapped_columns_place_items_across_cross_axis() {
    let html = "<!doctype html><body><div id='menu'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>";
    let css = "html, body, #a, #b, #c { display:block; margin:0 } #menu { display:flex; flex-direction:column; flex-wrap:wrap; width:100px; height:100px; row-gap:10px; column-gap:10px } #a, #b, #c { flex:0 0 40px; width:30px }";
    let (output, _, layout) = pipeline(html, css, 100.0);
    let rects = ["#a", "#b", "#c"].map(|selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    });
    assert_eq!(rects[0], PhysicalRect::new(0.0, 0.0, 30.0, 40.0));
    assert_eq!(rects[1], PhysicalRect::new(0.0, 50.0, 30.0, 40.0));
    assert_eq!(rects[2], PhysicalRect::new(55.0, 0.0, 30.0, 40.0));

    let reversed = css.replace("flex-wrap:wrap", "flex-wrap:wrap-reverse");
    let (output, _, layout) = pipeline(html, &reversed, 100.0);
    let a = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#a")))
        .unwrap();
    let c = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#c")))
        .unwrap();
    assert_eq!((a.rect.origin.x, c.rect.origin.x), (55.0, 0.0));
}

#[test]
fn flex_basis_honors_border_box_padding_and_border_constraints() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='flex'><div id='item'></div></div></body>",
        "html, body, #item { display:block; margin:0 } #flex { display:flex; width:200px; justify-content:center } #item { flex-basis:100px; box-sizing:border-box; padding-left:10px; padding-right:10px; border-left-width:5px; border-right-width:5px; border-left-style:solid; border-right-style:solid }",
        200.0,
    );
    let item = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#item")))
        .unwrap();
    let FragmentKind::Box(geometry) = &item.kind else {
        panic!("expected flex item box")
    };
    assert_eq!(item.rect, PhysicalRect::new(50.0, 0.0, 100.0, 0.0));
    assert_eq!(geometry.content_rect.size.width, 70.0);
}

#[test]
fn definite_height_column_uses_main_axis_gap_and_alignment() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='flex'><div id='a'></div><div id='b'></div></div></body>",
        "html, body, #a, #b { display:block; margin:0 } #flex { display:flex; flex-direction:column; width:200px; height:300px; justify-content:space-between; align-items:center; row-gap:10px } #a, #b { flex-basis:50px; width:40px }",
        200.0,
    );
    let rects = ["#a", "#b"].map(|selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    });
    assert_eq!(rects[0], PhysicalRect::new(80.0, 0.0, 40.0, 50.0));
    assert_eq!(rects[1], PhysicalRect::new(80.0, 250.0, 40.0, 50.0));
}

#[test]
fn flex_main_axis_auto_margins_absorb_positive_free_space() {
    let (output, _, row) = pipeline(
        "<!doctype html><body><div id='row'><div id='a'></div><div id='b'></div></div></body>",
        "html, body, #a, #b { display:block; margin:0 } #row { display:flex; width:300px } #a, #b { flex:0 0 50px } #b { margin-left:auto }",
        300.0,
    );
    let b = row
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#b")))
        .unwrap();
    assert_eq!(b.rect.origin.x, 250.0);

    let (output, _, column) = pipeline(
        "<!doctype html><body><div id='column'><div id='a'></div><div id='b'></div></div></body>",
        "html, body, #a, #b { display:block; margin:0 } #column { display:flex; flex-direction:column; width:100px; height:300px } #a, #b { flex:0 0 50px } #b { margin-top:auto }",
        100.0,
    );
    let b = column
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#b")))
        .unwrap();
    assert_eq!(b.rect.origin.y, 250.0);
}

#[test]
fn flex_cross_axis_auto_margins_centre_a_column_item() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='column'><div id='a'></div></div></body>",
        "html, body, #a { display:block; margin:0 } #column { display:flex; flex-direction:column; width:400px; height:100px } #a { width:200px; height:30px; margin-left:auto; margin-right:auto }",
        400.0,
    );
    let a = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#a")))
        .unwrap();
    assert_eq!(a.rect.origin.x, 100.0);
}

#[test]
fn positioned_auto_width_maximum_re_solves_both_auto_margins() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=host><div id=cap></div><div id=unbounded></div><div id=one></div><div id=fixed></div><div id=floor></div></div><div id=rtlhost><div id=rtlfloor></div></div></body>",
        "html,body,div { display:block; margin:0; padding:0 } #host { position:relative; display:flex; flex-direction:column; align-items:center; width:868px; height:574px; margin-left:296px } #host > div { position:absolute; left:0; right:0; margin:0 auto } #cap { bottom:367.5px; width:auto; max-width:800px; height:114px } #unbounded { top:0; height:20px } #host>#one { top:200px; left:10px; right:30px; max-width:400px; height:20px; margin-right:0; box-sizing:border-box; padding:10px; border:2px solid } #host>#fixed { top:250px; left:10px; right:30px; max-width:400px; height:20px; margin-left:5px; margin-right:7px } #floor { top:300px; min-width:1000px; height:20px } #rtlhost { position:relative; width:868px; height:574px; margin-left:296px; direction:rtl } #rtlfloor { position:absolute; left:0; right:0; margin:0 auto; min-width:1000px; height:20px }",
        1180.0,
    );
    let box_for = |selector| fragment(&layout, find(&output.dom, selector));
    // Exact independent Chromium geometry: 868px initial auto width
    // becomes 800px after max-width; 34px auto margins must be re-solved.
    assert_eq!(
        box_for("#cap").rect,
        PhysicalRect::new(330.0, 92.5, 800.0, 114.0)
    );
    let FragmentKind::Box(cap) = &box_for("#cap").kind else {
        panic!("expected positioned box");
    };
    assert_eq!(cap.margin.left, 34.0);
    assert_eq!(cap.margin.right, 34.0);
    // No max/min constraint: auto width still fills its insets.
    assert_eq!(
        box_for("#unbounded").rect,
        PhysicalRect::new(296.0, 0.0, 868.0, 20.0)
    );
    // With only one auto margin, the entire positive remainder belongs
    // to that margin, including the border-box sizing constraint.
    let one = box_for("#one");
    assert_eq!(one.rect.origin.x, 734.0);
    assert_eq!(one.rect.size.width, 400.0);
    let FragmentKind::Box(one) = &one.kind else {
        panic!("expected positioned box");
    };
    assert_eq!(one.margin.left, 428.0);
    assert_eq!(one.margin.right, 0.0);
    // Fixed margins are not converted into auto margins.
    assert_eq!(box_for("#fixed").rect.origin.x, 311.0);
    // A min-width floor wider than the containing block creates negative
    // free space. The direction-selected end margin absorbs it.
    for (selector, rect, left, right) in [
        (
            "#floor",
            PhysicalRect::new(296.0, 300.0, 1000.0, 20.0),
            0.0,
            -132.0,
        ),
        (
            "#rtlfloor",
            PhysicalRect::new(164.0, 574.0, 1000.0, 20.0),
            -132.0,
            0.0,
        ),
    ] {
        let child = box_for(selector);
        assert_eq!(child.rect, rect);
        let FragmentKind::Box(geometry) = &child.kind else {
            panic!("expected positioned box");
        };
        assert_eq!(geometry.margin.left, left);
        assert_eq!(geometry.margin.right, right);
    }
}

#[test]
fn max_width_clamp_centres_a_block_with_auto_margins() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='box'></div></body>",
        "html, body { display:block; margin:0 } #box { display:block; max-width:200px; margin-left:auto; margin-right:auto; height:30px }",
        420.0,
    );
    let box_node = find(&output.dom, "#box");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(box_node))
        .unwrap();
    assert_eq!(fragment.rect.size.width, 200.0);
    assert_eq!(fragment.rect.origin.x, 110.0);
}

#[test]
fn class_mutation_rebuilds_flex_geometry_for_the_new_dom_revision() {
    let mut output = parse_document(
        "<!doctype html><body><div id='flex' class='row'><div id='a'></div><div id='b'></div></div></body>",
    );
    let sheet = parse_stylesheet(
        "html, body, #a, #b { display:block; margin:0 } #flex { display:flex; width:200px; height:200px } #flex.row { flex-direction:row } #flex.column { flex-direction:column } #a, #b { flex-basis:50px }",
    );
    let render = |dom: &render_dom::Dom| {
        let styles = compute_document_styles(
            dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(dom, &styles, &FormattingLimits::default());
        layout_formatting_tree(
            dom,
            &formatting,
            &styles,
            LayoutOptions {
                viewport: crate::PhysicalSize {
                    width: 200.0,
                    height: 200.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
        )
    };
    let flex = find(&output.dom, "#flex");
    let b = find(&output.dom, "#b");
    let before = render(&output.dom);
    let before_rect = before
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(b))
        .unwrap()
        .rect;

    output.dom.set_attribute(flex, "class", "column").unwrap();
    let after = render(&output.dom);
    let after_rect = after
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(b))
        .unwrap()
        .rect;
    assert_eq!(after.fragments.dom_revision, output.dom.revision());
    assert!(before_rect.origin.x > after_rect.origin.x);
    assert!(after_rect.origin.y > before_rect.origin.y);
}

#[test]
fn flex_layout_stops_cleanly_at_the_fragment_limit() {
    let output = parse_document(
        "<!doctype html><body><div id='flex'><div></div><div></div><div></div><div></div></div></body>",
    );
    let sheet = parse_stylesheet("html, body, div { display:block } #flex { display:flex }");
    let styles = compute_document_styles(
        &output.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let layout = layout_formatting_tree(
        &output.dom,
        &formatting,
        &styles,
        LayoutOptions {
            limits: LayoutLimits {
                max_fragments: 4,
                ..LayoutLimits::default()
            },
            ..LayoutOptions::default()
        },
        &SimpleTextMeasurer,
    );
    assert!(layout.fragments.iter().count() <= 4);
    assert!(
        layout
            .diagnostics
            .iter()
            .any(|diagnostic| { diagnostic.code == LayoutDiagnosticCode::FragmentLimit })
    );
}

#[test]
fn replaced_block_with_horizontal_auto_margins_centers_in_its_container() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><img id='logo' src='x.png' width='270' height='129'></body>",
        "html, body { display:block; margin:0 } #logo { display:block; margin:33px auto 0 auto }",
        1000.0,
    );
    let logo = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#logo")))
        .expect("logo fragment");
    assert_eq!(logo.rect.origin.x, 365.0);
}

#[test]
fn absolute_left_50_percent_with_negative_margin_centers_the_logo() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='head'><img id='logo' src='x.png' width='270' height='129'></div></body>",
        "html, body, div { display:block; margin:0 } #head { position:relative; width:1000px; height:400px } #logo { position:absolute; bottom:10px; left:50%; margin-left:-135px }",
        1000.0,
    );
    let logo = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#logo")))
        .expect("logo fragment");
    assert_eq!(logo.rect.origin.x, 365.0);
    assert_eq!(logo.rect.origin.y, 400.0 - 10.0 - 129.0);
}

/// An image store that knows the intrinsic size of one element, which is all
/// the replaced sizing of an inline `svg` reads from it.
struct OneIntrinsicSize(NodeId, (u32, u32));

impl ImageResourceProvider for OneIntrinsicSize {
    fn intrinsic_size_for_node(&self, node: NodeId) -> Option<(u32, u32)> {
        (node == self.0).then_some(self.1)
    }
}

#[test]
fn resource_loaded_image_contributes_intrinsic_width_even_inside_a_zero_height_clip() {
    // Independently authored Chromium fixture: the loaded resource alone
    // supplies 300x200. Both display modes contribute width300 to the
    // shrink-to-fit float even though an ancestor clips it at height0.
    // Additional cases exercise a definite height ratio transfer, an
    // explicit maximum, and a definite width overriding the resource.
    for (image_css, natural, expected) in [
        ("display:block", (300, 200), 300.0),
        ("display:inline", (300, 200), 300.0),
        ("display:block;height:100px", (400, 200), 200.0),
        ("display:inline;max-width:220px", (300, 200), 220.0),
        ("display:block;width:150px", (300, 200), 173.0),
    ] {
        let output = parse_document(
            "<!doctype html><body><div id=host><div id=outer><div id=first></div><div id=clip><img id=image src=known.svg></div></div></div></body>",
        );
        let image = find(&output.dom, "#image");
        let sheet = parse_stylesheet(&format!(
            "html,body,div{{margin:0;padding:0}} #host{{display:flow-root;width:600px}} #outer{{float:left}} #first{{display:block;width:173px;height:30px}} #clip{{height:0;overflow:hidden}} #image{{{image_css}}}"
        ));
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let images = OneIntrinsicSize(image, natural);
        let layout = layout_formatting_tree_with_images(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions {
                viewport: crate::PhysicalSize {
                    width: 600.0,
                    height: 600.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
            Some(&images),
        );
        assert_eq!(
            fragment(&layout, find(&output.dom, "#outer")).rect,
            PhysicalRect::new(0.0, 0.0, expected, 30.0),
            "{image_css}"
        );
        assert_eq!(
            fragment(&layout, find(&output.dom, "#clip")).rect,
            PhysicalRect::new(0.0, 30.0, expected, 0.0),
            "{image_css}"
        );
    }
}

#[test]
fn loaded_image_width_constraints_transfer_to_auto_height_only() {
    // Exact independent real Chromium controls use a resource with a 2:1
    // natural ratio. Explicit heights remain authoritative, including when
    // both dimensions are specified or a min-height forces a larger box.
    for (css, expected) in [
        ("max-width:200px", (200.0, 100.0)),
        ("min-width:600px", (600.0, 300.0)),
        ("width:300px;max-width:200px", (200.0, 100.0)),
        ("height:150px;max-width:200px", (200.0, 150.0)),
        ("width:300px;height:120px;max-width:200px", (200.0, 120.0)),
        (
            "box-sizing:border-box;padding:10px;border:2px solid;max-width:224px",
            (224.0, 124.0),
        ),
        ("max-width:200px;min-height:120px", (200.0, 120.0)),
        ("max-width:500px", (400.0, 200.0)),
    ] {
        let output = parse_document("<!doctype html><body><img id=image src=known.svg></body>");
        let image = find(&output.dom, "#image");
        let sheet = parse_stylesheet(&format!(
            "html,body{{margin:0;padding:0}} #image{{display:block;{css}}}"
        ));
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let images = OneIntrinsicSize(image, (400, 200));
        let layout = layout_formatting_tree_with_images(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions {
                viewport: crate::PhysicalSize {
                    width: 1180.0,
                    height: 690.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
            Some(&images),
        );
        let rect = fragment(&layout, image).rect;
        assert_eq!((rect.size.width, rect.size.height), expected, "{css}");
    }
}

/// An author `width: auto` overrides the presentation hint that carries an
/// `svg`'s `width`, and layout cannot measure the svg's contents. The svg is a
/// replaced element, so it takes its intrinsic size from the raster instead.
#[test]
fn an_inline_svg_with_an_auto_width_takes_its_intrinsic_size() {
    let output = parse_document(
        "<!doctype html><body><svg id='logo' width='40' height='10'><rect width='40' height='10'/></svg></body>",
    );
    let logo = find(&output.dom, "#logo");
    let sheet = parse_stylesheet(
        "html, body { display:block; margin:0 } svg { display:inline-block; width:auto }",
    );
    let styles = compute_document_styles(
        &output.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let images = OneIntrinsicSize(logo, (40, 10));
    let layout = layout_formatting_tree_with_images(
        &output.dom,
        &formatting,
        &styles,
        LayoutOptions {
            viewport: crate::PhysicalSize {
                width: 1000.0,
                height: 600.0,
            },
            ..LayoutOptions::default()
        },
        &SimpleTextMeasurer,
        Some(&images),
    );
    let logo_fragment = fragment(&layout, logo);
    assert_eq!(logo_fragment.rect.size.width, 40.0);
    assert_eq!(logo_fragment.rect.size.height, 10.0);
}

#[test]
fn an_inline_block_sums_its_atomic_children_and_their_margins() {
    // CSS 2.1 §10.3.9 / §10.3.5: an inline-block's max-content width includes
    // each inline-level child's margin box. Bing's scope bar is six
    // `display:inline-block` list items with `margin-right:36px`; dropping the
    // margins measured the bar at one item's width and wrapped it into rows.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='head'><div id='nav'><span class='item'></span>\
         <span class='item'></span><span class='item'></span><span class='item'></span>\
         <span class='item'></span><span class='item'></span></div></div></body>",
        "html, body, div, span { display: block; margin: 0 } \
         #head { display: flex; width: 900px } #nav { display: inline-block } \
         #nav .item { display: inline-block; width: 26px; margin-right: 36px }",
        900.0,
    );
    let nav = fragment(&layout, find(&output.dom, "#nav"));
    assert_eq!(nav.rect.size.width, 26.0 * 6.0 + 36.0 * 6.0);
    assert_eq!(nav.rect.size.height, 19.2);
}

#[test]
fn generated_absolute_anchor_survives_collapsed_margin_and_keeps_static_axis() {
    use render_css::pseudo::PseudoElement::{After, Before};
    let (output, styles, layout) = pipeline(
        "<!doctype html><body><div id=entry></div><div id=external></div><div id=local></div><div id=static></div></body>",
        "html,body,div{display:block}body{margin:8px}
         #entry{margin-top:28px;height:40px}
         #external{height:20px}
         #external::after{content:'';position:absolute;right:0;bottom:0;width:30px;height:20px}
         #local{position:relative;margin-top:30px;width:120px;height:60px}
         #local::before{content:'';position:absolute;right:0;bottom:0;width:20px;height:20px}
         #static{margin-top:40px;width:90px;height:30px}
         #static::before{content:'';position:absolute;left:150px;width:20px;height:20px}",
        320.0,
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let generated = |host, pseudo| {
        let key = render_css::pseudo::style_source(find(&output.dom, host), pseudo);
        layout
            .fragments
            .iter()
            .find(|fragment| {
                fragment.source.is_none()
                    && matches!(fragment.kind, FragmentKind::Box(_))
                    && formatting
                        .get(fragment.formatting_node)
                        .and_then(|node| node.style_source)
                        == Some(key)
            })
            .expect("generated principal box")
            .rect
    };
    assert_eq!(
        generated("#external", After),
        PhysicalRect::new(290.0, 580.0, 30.0, 20.0)
    );
    let local = fragment(&layout, find(&output.dom, "#local")).rect;
    assert_eq!(
        generated("#local", Before),
        PhysicalRect::new(local.right() - 20.0, local.bottom() - 20.0, 20.0, 20.0)
    );
    let static_host = fragment(&layout, find(&output.dom, "#static")).rect;
    assert_eq!(
        generated("#static", Before),
        PhysicalRect::new(150.0, static_host.origin.y, 20.0, 20.0)
    );
}

#[test]
fn an_absolute_after_pseudo_element_lays_out_against_its_host() {
    // Bing's language pills are `#est_switch .est_common::after` with
    // `content: ''; position:absolute; left:0; right:0; top:4px; height:32px`.
    // The generated box must be as wide as the host's padding box and start
    // four pixels below its top.
    let (output, styles, layout) = pipeline(
        "<!doctype html><body><div id='switch'><div id='cn'>国内版</div></div></body>",
        "html, body, div { display: block; margin: 0 } \
         #switch { position: relative; width: 200px; height: 40px } \
         #cn { display: inline-block; position: relative; width: 76px; height: 37px; \
               padding: 6px 14px 5px; box-sizing: border-box } \
         #cn::after { content: ''; position: absolute; left: 0; right: 0; top: 4px; \
                      height: 32px; background: red }",
        400.0,
    );
    let host = fragment(&layout, find(&output.dom, "#cn"));
    let generated = layout
        .fragments
        .iter()
        .find(|fragment| {
            fragment.source.is_none()
                && (fragment.rect.origin.x - host.rect.origin.x).abs() < 0.01
                && (fragment.rect.origin.y - host.rect.origin.y - 4.0).abs() < 0.01
        })
        .expect("the ::after box exists");
    assert!((generated.rect.size.width - 76.0).abs() < 0.01);
    assert!((generated.rect.size.height - 32.0).abs() < 0.01);
    // The pseudo-element's computed style is in the same table under a
    // synthetic id, and it is the one that carries the red background.
    let after = render_css::pseudo::style_source(
        find(&output.dom, "#cn"),
        render_css::pseudo::PseudoElement::After,
    );
    assert!(styles.contains_key(&after));
    assert_eq!(
        styles[&after]
            .get("content")
            .map(render_css::computed::ComputedValue::css_text),
        Some("''")
    );
}

#[test]
fn nested_float_border_box_contributes_outer_size_to_flex_item() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><header id=bar><div id=icon></div><div id=wrapper><a id=button><span>Go</span></a></div></header></body>",
        "html,body{margin:0;display:block}header{display:flex;justify-content:flex-end;width:300px;height:48px} \
        #icon{width:48px;height:48px;flex-shrink:0} \
        #wrapper{height:48px;box-sizing:border-box;padding:4px} \
        #button{float:right;display:inline-block;min-width:85px;min-height:40px;box-sizing:border-box;padding:10px 12px;line-height:18px} \
        #button span{display:block}",
        300.0,
    );
    let wrapper = fragment(&layout, find(&output.dom, "#wrapper"));
    let button = fragment(&layout, find(&output.dom, "#button"));
    let icon = fragment(&layout, find(&output.dom, "#icon"));
    assert_eq!(
        wrapper.rect.size.width, 93.0,
        "the floated border-box and its wrapper padding are part of the flex item contribution"
    );
    assert_eq!(button.rect.size.width, 85.0);
    assert_eq!(button.rect.origin.x, wrapper.rect.origin.x + 4.0);
    assert!(
        icon.rect.right() <= button.rect.origin.x,
        "adjacent controls cannot overlap"
    );
}

#[test]
fn absolute_generated_before_does_not_push_button_content_down() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=toolbar><a id=sign><span id=label>Sign in</span></a><a id=apps><svg id=icon width=24 height=24></svg></a></div></body>",
        "html,body,div { display:block; margin:0 } \
         #toolbar { width:200px; height:48px; } \
         a { position:relative; display:inline-block; box-sizing:border-box; float:right; } \
         #sign { min-width:85px; min-height:40px; padding:10px 12px; } \
         #label { display:block; height:18px; line-height:18px; } \
         #apps { width:40px; height:40px; padding:8px; } \
         a::before { content:''; position:absolute; inset:0; width:100%; height:100%; opacity:0; }",
        300.0,
    );
    let sign = fragment(&layout, find(&output.dom, "#sign"));
    let label = fragment(&layout, find(&output.dom, "#label"));
    let apps = fragment(&layout, find(&output.dom, "#apps"));
    let icon = fragment(&layout, find(&output.dom, "#icon"));
    assert_eq!(
        sign.rect.size.height, 40.0,
        "absolute pseudo must not increase button height"
    );
    assert_eq!(
        label.rect.origin.y - sign.rect.origin.y,
        10.0,
        "absolute pseudo must not reserve space above text"
    );
    assert_eq!(apps.rect.size.height, 40.0);
    assert_eq!(
        icon.rect.origin.y - apps.rect.origin.y,
        8.0,
        "absolute pseudo must not reserve space above the replaced element"
    );
}

#[test]
fn an_absolute_box_with_no_insets_shrinks_to_fit_at_its_static_position() {
    // CSS 2.1 §10.3.7: left, width and right all auto means the static position
    // plus shrink-to-fit. Stretching to the containing block made Bing's
    // language switch as wide as the search box.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='head'><div id='box'><div id='a'></div>\
         <div id='b'></div></div></div></body>",
        "html, body, div { display: block; margin: 0 } \
         #head { position: relative; width: 400px; height: 40px } \
         #box { position: absolute; top: 0; margin-left: 20px } \
         #box div { display: inline-block; width: 76px; margin-right: 4px; height: 37px }",
        400.0,
    );
    let container = fragment(&layout, find(&output.dom, "#box"));
    assert_eq!(container.rect.origin.x, 20.0);
    assert_eq!(container.rect.size.width, 76.0 * 2.0 + 4.0 * 2.0);
}

#[test]
fn static_position_inline_start_uses_the_unpositioned_parent_in_both_directions() {
    for direction in ["ltr", "rtl"] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='cb'><div id='parent'><div id='overlay'>\
             <div id='fixed'></div><div id='nested'></div></div><div id='explicit'></div>\
             </div></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} \
                 #cb {{ position:relative; width:400px; height:100px; margin-left:40px }} \
                 #parent {{ direction:{direction}; width:200px; margin-left:30px; \
                    padding:0 20px; border:2px solid transparent }} \
                 #overlay {{ position:absolute; width:40px; height:20px; margin-inline-start:10px }} \
                 #fixed {{ position:fixed; left:7px; top:9px; width:4px; height:4px }} \
                 #nested {{ position:absolute; left:5px; top:3px; width:4px; height:4px }} \
                 #explicit {{ position:absolute; left:12px; top:0; width:16px; height:8px }}"
            ),
            800.0,
        );
        let parent = fragment(&layout, find(&output.dom, "#parent"));
        let FragmentKind::Box(geometry) = &parent.kind else {
            panic!("expected block fragment");
        };
        let content = geometry.content_rect;
        let overlay = fragment(&layout, find(&output.dom, "#overlay")).rect;
        let expected_x = if direction == "rtl" {
            content.right() - 10.0 - 40.0
        } else {
            content.origin.x + 10.0
        };
        assert_eq!(overlay.origin.x, expected_x, "{direction}");
        assert_eq!(overlay.origin.y, content.origin.y, "{direction}");
        assert_eq!(
            fragment(&layout, find(&output.dom, "#fixed")).rect,
            PhysicalRect::new(7.0, 9.0, 4.0, 4.0),
            "viewport-fixed descendant must not move in {direction}"
        );
        assert_eq!(
            fragment(&layout, find(&output.dom, "#nested")).rect,
            PhysicalRect::new(overlay.origin.x + 5.0, overlay.origin.y + 3.0, 4.0, 4.0)
        );
        assert_eq!(
            fragment(&layout, find(&output.dom, "#explicit")).rect,
            PhysicalRect::new(52.0, 0.0, 16.0, 8.0)
        );
    }
}

#[test]
fn positioned_blocks_keep_their_ordered_static_flow_cursor_and_margin_collapse() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='cb'><div id='normal'><div id='before'></div>\
         <div id='one'></div><div id='between'></div><div id='two'></div>\
         <div id='after'></div><div id='explicit'></div></div></div>\
         <div id='collapsed'><div id='cBefore'></div><div id='cOne'></div>\
         <div id='cBetween'></div><div id='cTwo'></div></div></body>",
        "html,body,div { display:block; margin:0 } body { padding:10px } \
         #cb { position:relative; width:300px; height:200px; padding:3px; border:1px solid black } \
         #normal { padding:5px; border:2px solid black } \
         #one { height:20px; margin-bottom:12px } \
         #two { height:30px; margin-top:8px; margin-bottom:-3px } \
         #before,#between,#after,#cBefore,#cBetween { position:absolute; width:10px; height:10px } \
         #explicit { position:absolute; top:2px; left:4px; width:10px; height:10px } \
         #collapsed { width:300px; margin-top:4px } \
         #cOne { height:20px; margin-top:16px; margin-bottom:11px } \
         #cTwo { height:30px; margin-top:8px }",
        800.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    // Exact independent Chromium geometry: overlays neither advance flow nor
    // participate in the collapsed sibling margins.
    assert_eq!(rect("#before"), PhysicalRect::new(21.0, 21.0, 10.0, 10.0));
    assert_eq!(rect("#between"), PhysicalRect::new(21.0, 53.0, 10.0, 10.0));
    assert_eq!(rect("#after"), PhysicalRect::new(21.0, 80.0, 10.0, 10.0));
    assert_eq!(rect("#explicit"), PhysicalRect::new(15.0, 13.0, 10.0, 10.0));
    assert_eq!(rect("#normal"), PhysicalRect::new(14.0, 14.0, 300.0, 73.0));
    assert_eq!(rect("#one"), PhysicalRect::new(21.0, 21.0, 286.0, 20.0));
    assert_eq!(rect("#two"), PhysicalRect::new(21.0, 53.0, 286.0, 30.0));
    assert_eq!(rect("#cBefore"), PhysicalRect::new(10.0, 234.0, 10.0, 10.0));
    assert_eq!(
        rect("#cBetween"),
        PhysicalRect::new(10.0, 265.0, 10.0, 10.0)
    );
    assert_eq!(
        rect("#collapsed"),
        PhysicalRect::new(10.0, 234.0, 300.0, 61.0)
    );
}

#[test]
fn a_shrink_to_fit_flex_row_sums_its_items() {
    // CSS Flexbox §9.9: the max-content main size of a row flex container is
    // the sum of its items' max-content contributions. Taking the widest child
    // (the block-container rule) made Bing's trend-rail button too narrow and
    // wrapped its label.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='head'><div id='box'><div id='a'>a</div>\
         <div id='b'>b</div></div></div></body>",
        "html, body, div { display: block; margin: 0 } \
         #head { position: relative; width: 400px; height: 40px } \
         #box { display: flex; position: absolute; right: 0; top: 0 } \
         #a { width: 20px } #b { width: 30px }",
        400.0,
    );
    let container = fragment(&layout, find(&output.dom, "#box"));
    assert_eq!(container.rect.size.width, 50.0);
}

#[test]
fn nested_block_flex_controls_include_outer_intrinsic_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=outer><div id=right><div id=row><div id=wrap><div id=control><div id=label></div></div></div></div></div></div></body>",
        "html,body,div{display:block;margin:0} #outer{display:flex;justify-content:end;width:300px} \
         #right,#row{display:flex;min-width:0;flex-shrink:0} #wrap{min-width:0} \
         #control{display:flex;min-width:0;max-width:100%;box-sizing:border-box;padding:0 14px;height:36px} \
         #label{width:46px;height:18px;flex-shrink:0}",
        400.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#right").size.width, 74.0);
    assert_eq!(rect("#control").size.width, 74.0);
    assert_eq!(rect("#label").size.width, 46.0);
    assert_eq!(rect("#label").origin.x, 240.0);
}

#[test]
fn stacked_normal_flow_blocks_use_widest_outer_intrinsic_contribution() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=outer><div id=wrap><div id=a></div><div id=b></div></div></div></body>",
        "html,body,div{display:block;margin:0} #outer{display:flex;width:300px} #wrap{flex-shrink:0} \
         #a{width:20px;padding:0 5px;height:10px} #b{width:40px;padding:0 10px;height:10px}",
        400.0,
    );
    assert_eq!(
        fragment(&layout, find(&output.dom, "#wrap"))
            .rect
            .size
            .width,
        60.0
    );
}

#[test]
fn a_percentage_width_flex_item_caps_its_content_based_minimum() {
    // A carousel track is `width:100%` inside a flex column and holds eleven
    // `width:100%` slides whose images are wider than the column. The automatic
    // minimum must use the percentage's used size (520px), not the summed
    // intrinsic widths of the slides (an 11x overflow in the live page).
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='body'><div id='track'>\
         <div id='s1' class='slide'><div class='wide'></div></div>\
         <div id='s2' class='slide'><div class='wide'></div></div>\
         <div id='s3' class='slide'><div class='wide'></div></div>\
         </div></div></body>",
        "html, body, div { display: block; margin: 0 } \
         #body { display: flex; width: 520px } \
         #track { display: flex; width: 100% } \
         .slide { flex-shrink: 0; width: 100% } \
         .wide { width: 900px }",
        1180.0,
    );
    let track = fragment(&layout, find(&output.dom, "#track"));
    assert_eq!(track.rect.size.width, 520.0);
    for id in ["#s1", "#s2", "#s3"] {
        let slide = fragment(&layout, find(&output.dom, id));
        assert_eq!(slide.rect.size.width, 520.0);
    }
}

#[test]
fn a_max_width_clamps_a_flex_items_intrinsic_contribution() {
    // CSS Sizing §3.1: intrinsic widths honor max-width. A search box with
    // `max-width:500px` inside a `flex-grow:1` header item used to contribute
    // its input's unclamped width, so the header's middle item took the whole
    // bar and pushed the account controls past the viewport.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='bar'><div id='left'></div><div id='center'>\
         <div id='search'></div></div></div></body>",
        "html, body, div { display: block; margin: 0 } \
         #bar { display: flex; width: 800px } \
         #left { width: 300px; flex: none } \
         #center { flex: 1 } \
         #search { width: 700px; max-width: 200px }",
        800.0,
    );
    let center = fragment(&layout, find(&output.dom, "#center"));
    let search = fragment(&layout, find(&output.dom, "#search"));
    assert_eq!(center.rect.size.width, 500.0);
    assert_eq!(search.rect.size.width, 200.0);
}

#[test]
fn a_percentage_width_image_in_a_row_flex_item_resolves_against_its_container() {
    // A cover image is `width:100%` inside a row flex container that is itself
    // 250px wide. Measuring the percentage against the viewport made the image
    // 1000px wide, and §4.5's automatic minimum then prevented it from shrinking
    // back into the card.
    let output = parse_document(
        "<!doctype html><body><div id='box'><img id='cover' src='cover.png'></div></body>",
    );
    let cover = find(&output.dom, "#cover");
    let sheet = parse_stylesheet(
        "html, body, div { display:block; margin:0 } #box { display:flex; width:250px } \
         #cover { display:block; width:100%; height:140px }",
    );
    let styles = compute_document_styles(
        &output.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let images = OneIntrinsicSize(cover, (672, 378));
    let layout = layout_formatting_tree_with_images(
        &output.dom,
        &formatting,
        &styles,
        LayoutOptions {
            viewport: crate::PhysicalSize {
                width: 1000.0,
                height: 600.0,
            },
            ..LayoutOptions::default()
        },
        &SimpleTextMeasurer,
        Some(&images),
    );
    let cover_fragment = fragment(&layout, cover);
    assert_eq!(cover_fragment.rect.size.width, 250.0);
    assert_eq!(cover_fragment.rect.size.height, 140.0);
}

#[test]
fn a_flex_column_sizes_an_image_to_its_intrinsic_width() {
    // Bing's QR popup is a column flex container holding one `img`. The
    // image's intrinsic 80x80 must survive flex layout; walking its children
    // reported a zero main size and left the QR blank.
    let output = parse_document(
        "<!doctype html><body><div id='box'><img id='qr' src='qr.png'></div></body>",
    );
    let qr = find(&output.dom, "#qr");
    let sheet = parse_stylesheet(
        "html, body, div { display:block; margin:0 } #box { display:flex; flex-direction:column;          align-items:center; width:125px; padding:14px } #qr { display:block }",
    );
    let styles = compute_document_styles(
        &output.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let images = OneIntrinsicSize(qr, (80, 80));
    let layout = layout_formatting_tree_with_images(
        &output.dom,
        &formatting,
        &styles,
        LayoutOptions {
            viewport: crate::PhysicalSize {
                width: 1000.0,
                height: 600.0,
            },
            ..LayoutOptions::default()
        },
        &SimpleTextMeasurer,
        Some(&images),
    );
    let qr_fragment = fragment(&layout, qr);
    assert_eq!(qr_fragment.rect.size.width, 80.0);
    assert_eq!(qr_fragment.rect.size.height, 80.0);
}

#[test]
fn absolute_right_inset_hugs_the_containing_block_right_edge() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='head'><div id='u'><span class='b'></span></div></div></body>",
        "html, body, div { display:block; margin:0 } #head { position:relative; width:800px; height:40px } #u { position:absolute; right:10px; top:4px } #u .b { display:inline-block; width:70px; height:24px }",
        800.0,
    );
    let u = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#u")))
        .expect("header fragment");
    assert_eq!(u.rect.size.width, 70.0);
    assert_eq!(u.rect.origin.x, 800.0 - 10.0 - 70.0);
    assert_eq!(u.rect.origin.y, 4.0);
}

#[test]
fn fixed_positioning_anchors_to_the_viewport_and_ignores_scrolling() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='side'></div></body>",
        "html, body, div { display:block; margin:0 } #side { position:fixed; right:24px; bottom:44px; width:44px; height:88px }",
        800.0,
    );
    let side = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#side")))
        .expect("side widget fragment");
    assert_eq!(side.rect.origin.x, 800.0 - 24.0 - 44.0);
    assert_eq!(side.rect.origin.y, 600.0 - 44.0 - 88.0);
}

#[test]
fn absolute_replaced_box_is_centered_by_left_and_negative_margin_despite_text_align() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='lg'><img id='logo' src='x.png' width='270' height='129'></div></body>",
        "html, body, div { display:block; margin:0 } #lg { position:relative; width:800px; text-align:center } #logo { position:absolute; left:50%; bottom:15px; margin-left:-135px }",
        2560.0,
    );
    let logo = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#logo")))
        .expect("logo fragment");
    assert_eq!(logo.rect.origin.x, 400.0 - 135.0);
}

#[test]
fn inline_block_input_and_submit_wrappers_share_one_full_height_row() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><form id='form'><span class='ipt'><input id='kw'></span><span class='btn'><input id='su'></span></form></body>",
        "html, body, form, input { display:block; margin:0 } .ipt, .btn { display:inline-block; vertical-align:top } .ipt { width:546px; height:44px } .btn { width:108px; height:44px }",
        800.0,
    );
    let fragment_for = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("wrapper fragment")
            .rect
    };
    let ipt = fragment_for(".ipt");
    let btn = fragment_for(".btn");
    assert_eq!(btn.origin.x, ipt.origin.x + 546.0);
    assert_eq!(btn.origin.y, ipt.origin.y);
    assert_eq!(btn.size.height, 44.0);
}

// Regression test for the zhihu.com signin page: `.SignFlowHomepage-content`
// is a block-level column flex container with `align-items:center` inside a
// stretched page shell. Its auto width must fill the containing block (the
// flex line) instead of growing to max-content, and its narrow login card
// must be centered on the cross axis.
#[test]
fn column_flex_container_fills_containing_block_and_centers_narrow_children() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='home'><div id='content'><div id='card'></div></div></div></body>",
        "html, body, div { display:block; margin:0 } \
         #home { display:flex; flex-direction:column; height:600px } \
         #content { display:flex; flex-direction:column; align-items:center; justify-content:center; flex:1 1; min-height:100% } \
         #card { width:400px; height:503px }",
        1770.0,
    );
    let fragment_for = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("fragment")
            .rect
    };
    let content = fragment_for("#content");
    assert_eq!(content.origin.x, 0.0);
    assert_eq!(content.size.width, 1770.0);
    assert_eq!(content.size.height, 600.0);
    let card = fragment_for("#card");
    assert_eq!(card.size.width, 400.0);
    assert_eq!(card.origin.x, (1770.0 - 400.0) / 2.0);
    // NOTE: browsers also center the card vertically (justify-content:center
    // against the post-flexed definite main size of the grown #content item,
    // CSS Flexbox §4.1). That requires the flexed main size to reach the
    // nested flex layout through block.rs's specified-content-height, which
    // currently only reads the `height` property; until block.rs grows a
    // forced-content-height parameter the card sticks to the top (y = 0).
    // The horizontal cross-axis centering that keeps the card on-screen is
    // asserted above and is the behavior this regression covers.
}

#[test]
fn auto_column_flex_min_height_is_a_floor_not_a_preferred_height() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=outer><div id=grid><div id=item><div id=wrapper><div id=inner><div id=track><div id=control></div></div></div></div></div></div></div><div id=small><div></div></div><div id=large><div id=center></div></div><div id=row><div id=rowchild></div></div></body>",
        "html,body,div{display:block;margin:0}          #outer,#small,#large,#inner{display:flex;flex-direction:column;width:300px}          #grid{display:grid;min-width:0} #inner{min-height:0;flex:1 1 0%;overflow-x:clip}          #track{display:grid;grid-template-rows:36px;padding:8px;box-sizing:border-box} #control{height:36px}          #small{min-height:12px} #small>div,#center,#rowchild{height:52px}          #large{min-height:100px;justify-content:center} #row{display:flex;min-height:100px;align-items:center}",
        900.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|f| f.source == Some(find(&output.dom, selector)))
            .expect("box fragment")
            .rect
    };
    for selector in [
        "#outer", "#grid", "#item", "#wrapper", "#inner", "#track", "#small",
    ] {
        assert_eq!(
            rect(selector).size.height,
            52.0,
            "{selector} must contain the actual 52px of content"
        );
    }
    assert_eq!(rect("#large").size.height, 100.0);
    assert_eq!(rect("#center").origin.y - rect("#large").origin.y, 24.0);
    assert_eq!(rect("#row").size.height, 100.0);
    assert_eq!(rect("#rowchild").origin.y - rect("#row").origin.y, 24.0);
}

// `justify-content` on a `flex-direction:column` container works on the
// vertical main axis: with `align-items:center` the item stack is centered
// on the cross axis too, `center` centers the stack in the definite
// container height, and `flex-end` pushes it to the bottom edge.
#[test]
fn column_flex_justify_content_positions_items_along_the_vertical_main_axis() {
    let html =
        "<!doctype html><body><div id='col'><div id='a'></div><div id='b'></div></div></body>";
    let css = "html, body, #a, #b { display:block; margin:0 } \
         #col { display:flex; flex-direction:column; align-items:center; width:200px; height:400px } \
         #a, #b { width:40px; height:50px }";
    let pipeline_with = |justify: &str| {
        let css = css.replace("#col {", &format!("#col {{ justify-content:{justify};"));
        pipeline(html, &css, 200.0)
    };
    let rect = |layout: &crate::solver::LayoutOutput,
                output: &render_html::ParseOutput,
                selector: &str| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("column item fragment")
            .rect
    };

    let (center_output, _, center) = pipeline_with("center");
    assert_eq!(
        rect(&center, &center_output, "#a"),
        PhysicalRect::new(80.0, 150.0, 40.0, 50.0)
    );
    assert_eq!(
        rect(&center, &center_output, "#b"),
        PhysicalRect::new(80.0, 200.0, 40.0, 50.0)
    );

    let (end_output, _, end) = pipeline_with("flex-end");
    assert_eq!(
        rect(&end, &end_output, "#a"),
        PhysicalRect::new(80.0, 300.0, 40.0, 50.0)
    );
    assert_eq!(
        rect(&end, &end_output, "#b"),
        PhysicalRect::new(80.0, 350.0, 40.0, 50.0)
    );
}

// A column flex container with `align-items:center` gives an auto-width child
// the fit-content size, and `center` is the *unsafe* default, so an item wider
// than the line overflows both edges. CSS Flexbox §9.4.8 and CSS Sizing 3 §5.2
// make fit-content `min(max-content, max(min-content, available))`: the
// available width is the clamp, but the min-content size is a floor under it,
// so a child whose own content cannot fit in the line keeps its min-content
// width and overflows, which is what a negative offset below records.
#[test]
fn column_flex_align_center_sizes_an_auto_width_item_to_fit_content() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='column'><div id='panel'><div id='inner'></div><div id='wide'></div></div></div></body>",
        "html, body, div { display:block; margin:0 } \
         #column { display:flex; flex-direction:column; align-items:center; width:800px; height:600px } \
         #panel { display:flex; flex-direction:column; align-items:center } \
         #inner { width:200px; height:100px } \
         #wide { width:2000px; height:10px }",
        800.0,
    );
    let fragment_for = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("fragment")
            .rect
    };
    let panel = fragment_for("#panel");
    // Flexbox §9.9.2.1: a single-line column's intrinsic cross size is
    // the widest item's contribution. Both widths are definite.
    assert_eq!(panel.size.width, 2000.0);
    // Unsafe centering splits the 1200px overflow between the two edges.
    assert_eq!(panel.origin.x, -600.0);
    let inner = fragment_for("#inner");
    assert_eq!(inner.size.width, 200.0);
    let expected_x = panel.origin.x + (panel.size.width - 200.0) / 2.0;
    assert!(
        (inner.origin.x - expected_x).abs() < 0.5,
        "inner box must be centered within the panel"
    );
}

// The floor only holds where the content itself cannot shrink. An item whose
// min-content width fits the line is still clamped by the line's width, which
// is what §9.4.8's `available` term is for and what keeps a `center`ed item of
// wrappable content on screen.
#[test]
fn column_flex_align_center_still_clamps_wrappable_content_to_the_line() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='column'><div id='panel'>first second third fourth fifth sixth seventh eighth ninth tenth eleventh twelfth</div></div></body>",
        "html, body, div { display:block; margin:0 } \
         #column { display:flex; flex-direction:column; align-items:center; width:300px; height:600px } \
         #panel { display:block; width:auto }",
        300.0,
    );
    let fragment_for = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("fragment")
            .rect
    };
    let panel = fragment_for("#panel");
    // max-content is all eleven words on one line, min-content is the widest
    // single word, and 300 is between them, so fit-content is the available
    // width.
    assert_eq!(panel.size.width, 300.0, "{panel:?}");
    assert!(panel.origin.x >= 0.0, "centered panel must stay on-screen");
    assert_eq!(panel.origin.x, 0.0);
}

// CSS 2 §10.5: a percentage height against an indefinite containing height
// computes to `auto`. Regression test for the bilibili feed: the
// `.vui_carousel { height: 100% }` pattern sat inside auto-height wrappers,
// resolved against a tentative 0-height parent, and reserved a large blank
// band above the feed. It must size its content instead.
#[test]
fn percentage_height_child_of_auto_height_parent_behaves_as_auto() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=wrap><div id=carousel><div id=slide></div></div></div></body>",
        "html, body, div { display:block; margin:0 } #slide { height:64px } #carousel { height:100% }",
        400.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("carousel fragment")
            .rect
    };
    // The 100% height computes to auto, so the carousel is exactly as tall
    // as its content and reserves no extra band.
    assert_eq!(rect("#carousel").size.height, 64.0);
    assert_eq!(rect("#carousel").origin.y, 0.0);
    assert_eq!(rect("#wrap").size.height, 64.0);
}

// A child of a block with a definite height resolves its percentage height
// against that height, including through intermediate percentage levels.
#[test]
fn percentage_height_child_of_definite_parent_fills_exactly() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=outer><div id=half><div id=leaf></div></div><div id=full></div></div></body>",
        "html, body, div { display:block; margin:0 } #outer { height:200px } #half { height:50% } #leaf { height:50% } #full { height:100% }",
        400.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("outer fragment")
            .rect
    };
    assert_eq!(rect("#half").size.height, 100.0);
    // #leaf resolves against #half's definite resolved height (100px).
    assert_eq!(rect("#leaf").size.height, 50.0);
    assert_eq!(rect("#full").size.height, 200.0);
    // The specified container height wins over the overflowing flow sum.
    assert_eq!(rect("#outer").size.height, 200.0);
}

// Flex column items are in-flow boxes: their percentage heights resolve
// against the container's definite height, and compute to auto (content
// sizing) when the column container's height is indefinite.
#[test]
fn flex_column_child_percentage_height_follows_container_definiteness() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=col><div id=a></div><div id=b></div></div></body>",
        "html, body, div { display:block; margin:0 } #col { display:flex; flex-direction:column; width:200px; height:300px } #a { height:50% } #b { height:25% }",
        200.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("flex column item fragment")
            .rect
    };
    assert_eq!(rect("#a").size.height, 150.0);
    assert_eq!(rect("#b").size.height, 75.0);
    assert_eq!(rect("#b").origin.y, 150.0);

    let (indefinite_output, _, indefinite) = pipeline(
        "<!doctype html><body><div id=flow><div id=item><div id=inner></div></div></div></body>",
        "html, body, div { display:block; margin:0 } #flow { display:flex; flex-direction:column; width:200px } #item { height:100% } #inner { height:40px }",
        200.0,
    );
    let item_rect = |selector| {
        indefinite
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&indefinite_output.dom, selector)))
            .expect("auto column item fragment")
            .rect
    };
    // The 100% height computes to auto, so the item hugs its content and
    // the auto-height column grows to fit it.
    assert_eq!(item_rect("#item").size.height, 40.0);
    assert_eq!(item_rect("#flow").size.height, 40.0);
}

// A column flex container with a definite width and height centers a
// fixed-size child on both axes: `align-items:center` offsets the cross
// axis (horizontal) by (line width - item width) / 2 and
// `justify-content:center` starts the main-axis (vertical) cursor at
// (container height - item height) / 2 (CSS Flexbox §9.5).
#[test]
fn column_flex_centering_offsets_child_on_both_axes() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='col'><div id='card'></div></div></body>",
        "html, body, div { display:block; margin:0 } \
         #col { display:flex; flex-direction:column; align-items:center; justify-content:center; width:1770px; height:600px } \
         #card { width:400px; height:503px }",
        1770.0,
    );
    let card = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#card")))
        .expect("card fragment")
        .rect;
    assert_eq!(card.size.width, 400.0);
    assert_eq!(card.size.height, 503.0);
    assert_eq!(card.origin.x, (1770.0 - 400.0) / 2.0);
    assert_eq!(card.origin.y, (600.0 - 503.0) / 2.0);
}

// `align-items:stretch` with an auto cross size (width) makes a column
// flex item fill the container's width instead of hugging its content
// (CSS Flexbox §9.5 cross-axis alignment).
#[test]
fn column_flex_stretch_item_fills_the_container_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='col'><div id='item'></div></div></body>",
        "html, body, div { display:block; margin:0 } \
         #col { display:flex; flex-direction:column; align-items:stretch; width:800px; height:400px } \
         #item { height:120px }",
        800.0,
    );
    let item = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#item")))
        .expect("stretched item fragment")
        .rect;
    assert_eq!(item.size.width, 800.0);
    assert_eq!(item.origin.x, 0.0);
    assert_eq!(item.size.height, 120.0);
    assert_eq!(item.origin.y, 0.0);
}

// Percentage paddings always resolve against the containing WIDTH
// (CSS 2 §10.5), so the classic `padding-top` aspect-ratio box keeps its
// width-derived size even inside auto-height ancestors. The interaction
// with this change: a `height: 100%` child inside such a padding-top box
// still computes to auto, because the padding box trick does not make the
// parent's height definite — aspect-ratio wrappers that need their content
// to fill the box must position it absolutely.
#[test]
fn padding_top_percentage_boxes_keep_width_based_resolution_under_auto_heights() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=frame><div id=ratio><div id=fill></div></div></div></body>",
        "html, body, div { display:block; margin:0 } #ratio { padding-top:100% } #fill { height:100% }",
        240.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("aspect ratio fragment")
            .rect
    };
    assert_eq!(rect("#ratio").size.height, 240.0);
    assert_eq!(rect("#frame").size.height, 240.0);
    // The percentage height of the empty fill child computes to auto.
    assert_eq!(rect("#fill").size.height, 0.0);
}

#[test]
fn aspect_ratio_supplies_auto_block_height_from_used_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=card></div></body>",
        "html, body, div { display:block; margin:0 } #card { width:320px; aspect-ratio:16 / 9; background:#123456 }",
        640.0,
    );
    let card = find(&output.dom, "#card");
    let rect = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(card))
        .expect("aspect-ratio card fragment")
        .rect;
    assert_eq!(rect.size.width, 320.0);
    assert!((rect.size.height - 180.0).abs() < 0.01);
}

#[test]
fn column_flow_places_six_items_in_three_columns_and_two_rows() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'>\
           <div id='a'></div><div id='b'></div><div id='c'></div>\
           <div id='d'></div><div id='e'></div><div id='f'></div>\
         </div></body>",
        "html, body, #grid, #grid > div { display:block; margin:0 } \
         #grid { display:grid; width:300px; grid-template-rows:50px 50px; \
                 grid-auto-flow:column; grid-auto-columns:50px; \
                 column-gap:4px; row-gap:10px }",
        300.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    };
    // The explicit two rows are the column height: six items make three
    // columns of two, not six rows of one.
    assert_eq!(rect("#a"), PhysicalRect::new(0.0, 0.0, 50.0, 50.0));
    assert_eq!(rect("#b"), PhysicalRect::new(0.0, 60.0, 50.0, 50.0));
    assert_eq!(rect("#c"), PhysicalRect::new(54.0, 0.0, 50.0, 50.0));
    assert_eq!(rect("#d"), PhysicalRect::new(54.0, 60.0, 50.0, 50.0));
    assert_eq!(rect("#e"), PhysicalRect::new(108.0, 0.0, 50.0, 50.0));
    assert_eq!(rect("#f"), PhysicalRect::new(108.0, 60.0, 50.0, 50.0));
    assert_eq!(rect("#grid").size.height, 110.0);
}

#[test]
fn row_flow_is_the_unchanged_default_and_can_be_written_explicitly() {
    let html = "<!doctype html><body><div id='grid'>\
                  <div id='a'></div><div id='b'></div><div id='c'></div>\
                  <div id='d'></div><div id='e'></div><div id='f'></div>\
                </div></body>";
    let css = "html, body, #grid, #grid > div { display:block; margin:0 } \
               #grid { display:grid; width:300px; grid-template-columns:100px 100px; \
                       grid-template-rows:30px 30px 30px; grid-auto-columns:50px }";
    let layout_for = |extra: &str| {
        let (output, _, layout) = pipeline(html, &format!("{css} {extra}"), 300.0);
        ["#a", "#b", "#c", "#d", "#e", "#f"]
            .into_iter()
            .map(|selector| {
                layout
                    .fragments
                    .iter()
                    .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
                    .unwrap()
                    .rect
            })
            .collect::<Vec<_>>()
    };
    let default = layout_for("");
    assert_eq!(default, layout_for("#grid { grid-auto-flow:row }"));
    assert_eq!(default[0], PhysicalRect::new(0.0, 0.0, 100.0, 30.0));
    assert_eq!(default[1], PhysicalRect::new(100.0, 0.0, 100.0, 30.0));
    assert_eq!(default[2], PhysicalRect::new(0.0, 30.0, 100.0, 30.0));
    assert_eq!(default[5], PhysicalRect::new(100.0, 60.0, 100.0, 30.0));
}

#[test]
fn column_dense_backfills_a_hole_left_by_a_sparse_explicit_item() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'>\
           <div id='explicit'></div><div id='a'></div><div id='b'></div><div id='c'></div>\
         </div></body>",
        "html, body, #grid, #grid > div { display:block; margin:0 } \
         #grid { display:grid; width:300px; grid-template-rows:30px 30px 30px; \
                 grid-auto-flow:column dense; grid-auto-columns:50px } \
         #explicit { grid-column:2; grid-row:3 } \
         #a, #b { grid-row:span 2 }",
        300.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    };
    // `a` and `b` span both rows of columns 1 and 2; the explicit item leaves
    // row 3 of column 1 empty. Dense packing restarts at the grid origin for
    // `c`, so it backfills that hole instead of starting column 3.
    assert_eq!(rect("#explicit"), PhysicalRect::new(50.0, 60.0, 50.0, 30.0));
    assert_eq!(rect("#a"), PhysicalRect::new(0.0, 0.0, 50.0, 60.0));
    assert_eq!(rect("#b"), PhysicalRect::new(50.0, 0.0, 50.0, 60.0));
    assert_eq!(rect("#c"), PhysicalRect::new(0.0, 60.0, 50.0, 30.0));
}

#[test]
fn auto_columns_size_to_their_column_max_content_contribution() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'>\
           <div id='a'></div><div id='b'></div><div id='c'></div>\
           <div id='d'></div><div id='e'></div><div id='f'></div>\
         </div></body>",
        "html, body, #grid, #grid > div { display:block; margin:0 } \
         #grid { display:grid; width:300px; grid-template-rows:20px 20px; \
                 grid-auto-flow:column; grid-auto-columns:auto; justify-content:start; \
                 column-gap:4px; row-gap:10px } \
         #a, #b { width:40px; height:20px } \
         #c, #d { width:60px; height:20px } \
         #e, #f { width:45px; height:20px }",
        300.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    };
    assert_eq!(rect("#a"), PhysicalRect::new(0.0, 0.0, 40.0, 20.0));
    assert_eq!(rect("#c"), PhysicalRect::new(44.0, 0.0, 60.0, 20.0));
    assert_eq!(rect("#e"), PhysicalRect::new(108.0, 0.0, 45.0, 20.0));
    assert_eq!(rect("#d"), PhysicalRect::new(44.0, 30.0, 60.0, 20.0));
    assert_eq!(rect("#grid").size.height, 50.0);
}

#[test]
fn grid_normal_stretches_auto_columns_without_overriding_explicit_item_widths() {
    // The corresponding explicit-start test above retains the intrinsic-only
    // positions. Under default normal, Chromium's independent geometry has
    // tracks 89/109/94 but item widths still 40/60/45.
    for (direction, a_x, c_x, e_x) in [("ltr", 0.0, 93.0, 206.0), ("rtl", 260.0, 147.0, 49.0)] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div><div id='c'></div><div id='d'></div><div id='e'></div><div id='f'></div></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} #grid {{ display:grid; width:300px; grid-template-rows:20px 20px; grid-auto-flow:column; grid-auto-columns:auto; column-gap:4px; row-gap:10px; direction:{direction} }} #a,#b {{ width:40px; height:20px }} #c,#d {{ width:60px; height:20px }} #e,#f {{ width:45px; height:20px }}"
            ),
            300.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(
            rect("#a"),
            PhysicalRect::new(a_x, 0.0, 40.0, 20.0),
            "{direction}"
        );
        assert_eq!(
            rect("#b"),
            PhysicalRect::new(a_x, 30.0, 40.0, 20.0),
            "{direction}"
        );
        assert_eq!(
            rect("#c"),
            PhysicalRect::new(c_x, 0.0, 60.0, 20.0),
            "{direction}"
        );
        assert_eq!(
            rect("#d"),
            PhysicalRect::new(c_x, 30.0, 60.0, 20.0),
            "{direction}"
        );
        assert_eq!(
            rect("#e"),
            PhysicalRect::new(e_x, 0.0, 45.0, 20.0),
            "{direction}"
        );
        assert_eq!(
            rect("#f"),
            PhysicalRect::new(e_x, 30.0, 45.0, 20.0),
            "{direction}"
        );
    }
}

#[test]
fn grid_explicit_items_resolve_box_sizing_margins_and_percent_width_in_their_area() {
    for (direction, a_x, b_x, c_x) in [("ltr", 7.0, 107.0, 204.0), ("rtl", 244.0, 158.0, 48.0)] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='grid'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} #grid {{ display:grid; width:300px; grid-template-columns:100px 100px 100px; grid-template-rows:40px; direction:{direction} }} #a {{ width:40px; height:10px; padding:5px; border:2px solid; margin-left:7px; margin-right:2px }} #b {{ box-sizing:border-box; width:40px; height:20px; padding:5px; border:2px solid; margin-left:7px; margin-right:2px }} #c {{ width:50%; height:20px; margin-left:4px; margin-right:2px }}"
            ),
            300.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(
            rect("#a"),
            PhysicalRect::new(a_x, 0.0, 54.0, 24.0),
            "{direction}"
        );
        assert_eq!(
            rect("#b"),
            PhysicalRect::new(b_x, 0.0, 40.0, 20.0),
            "{direction}"
        );
        assert_eq!(
            rect("#c"),
            PhysicalRect::new(c_x, 0.0, 50.0, 20.0),
            "{direction}"
        );
    }
}

#[test]
fn channel_sidebar_reduced_fixture_keeps_three_columns_inside_230px() {
    let links = [
        ("col", "专栏"),
        ("live", "直播"),
        ("activity", "活动"),
        ("classroom", "课堂"),
        ("community", "社区中心"),
        ("music", "新歌热榜"),
    ];
    let mut links_html = String::new();
    for (id, text) in links {
        std::fmt::write(
            &mut links_html,
            format_args!(
                "<a id='{id}' class='channel-link__right' href='#'>\
                   <span class='side-text'>{text}</span></a>"
            ),
        )
        .unwrap();
    }
    let html = format!(
        "<!doctype html><body><div id='right' class='channel-items__right'>{links_html}</div></body>"
    );
    let (output, _, layout) = pipeline(
        &html,
        "html, body, .channel-items__right, .channel-link__right { display:block; margin:0 } \
         .channel-items__right { display:grid; width:230px; grid-auto-flow:column; \
                                 grid-row-gap:10px; grid-column-gap:4px; grid-column:span 1; \
                                 grid-template-rows:repeat(2,1fr) } \
         .channel-link__right { width:74px; height:32px; font-size:13px; line-height:32px } \
         .side-text { display:block }",
        1180.0,
    );
    let right = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#right")))
        .unwrap()
        .rect;
    assert_eq!(right.size.width, 230.0);
    assert!((right.size.height - 74.0).abs() < 0.01, "{right:?}");

    let mut rows = std::collections::BTreeSet::new();
    let expected_x = [0.0, 0.0, 78.0, 78.0, 156.0, 156.0];
    for (index, (id, _)) in links.iter().enumerate() {
        let rect = layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, &format!("#{id}"))))
            .unwrap()
            .rect;
        assert!((rect.origin.x - expected_x[index]).abs() < 0.01);
        assert!(
            rect.origin.x + rect.size.width <= 230.0 + 0.01,
            "{id}: {rect:?}"
        );
        rows.insert(rect.origin.y.to_bits());
    }
    assert_eq!(rows.len(), 2, "six links must occupy exactly two rows");
}

#[test]
fn explicit_grid_column_and_row_lines_place_cards_in_requested_tracks() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=grid><div id=card></div></div></body>",
        "html, body, div { display:block; margin:0 } #grid { display:grid; width:300px; grid-template-columns:100px 100px 100px; grid-template-rows:40px 40px } #card { grid-column:2; grid-row:2; height:20px }",
        300.0,
    );
    let card = find(&output.dom, "#card");
    let rect = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(card))
        .expect("explicit grid card fragment")
        .rect;
    assert_eq!(rect.origin.x, 100.0);
    assert_eq!(rect.origin.y, 40.0);
}

#[test]
fn explicit_grid_spans_preserve_five_columns_and_leave_cards_beside_carousel() {
    let html = "<!doctype html><body><div id='grid'><div id='carousel'></div><div id='a'></div><div id='b'></div><div id='c'></div><div id='d'></div><div id='e'></div><div id='f'></div></div></body>";
    let css = "html, body, #carousel, #a, #b, #c, #d, #e, #f { display:block; margin:0 } #grid { display:grid; width:500px; grid-template-columns:repeat(5,1fr); gap:10px } #carousel { grid-column:1/3; grid-row:1/3; height:110px } #a, #b, #c, #d, #e, #f { height:50px }";
    let (output, _, layout) = pipeline(html, css, 500.0);
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    };
    assert_eq!(rect("#carousel"), PhysicalRect::new(0.0, 0.0, 194.0, 110.0));
    assert_eq!(rect("#a"), PhysicalRect::new(204.0, 0.0, 92.0, 50.0));
    assert_eq!(rect("#c"), PhysicalRect::new(408.0, 0.0, 92.0, 50.0));
    assert_eq!(rect("#d"), PhysicalRect::new(204.0, 60.0, 92.0, 50.0));
    assert_eq!(rect("#f"), PhysicalRect::new(408.0, 60.0, 92.0, 50.0));
    assert_eq!(rect("#grid").size.height, 110.0);
}

#[test]
fn negative_grid_lines_reference_the_final_explicit_boundary() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='last'></div></div></body>",
        "html, body, #last { display:block; margin:0 } #grid { display:grid; width:300px; grid-template-columns:repeat(3,1fr) } #last { grid-column:-2/-1; height:20px }",
        300.0,
    );
    let item = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#last")))
        .unwrap();
    assert_eq!(item.rect, PhysicalRect::new(200.0, 0.0, 100.0, 20.0));
}

#[test]
fn absolute_inset_height_is_definite_for_percentage_height_descendants() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='core'><div id='shim'></div><div id='overlay'><div id='slide'></div></div></div></body>",
        "html, body, #core, #shim, #overlay, #slide { display:block; margin:0 } #core { position:relative; width:200px } #shim { height:120px } #overlay { position:absolute; top:0; bottom:0; left:0; right:0 } #slide { height:100% }",
        200.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .unwrap()
            .rect
    };
    assert_eq!(rect("#overlay"), PhysicalRect::new(0.0, 0.0, 200.0, 120.0));
    assert_eq!(rect("#slide"), PhysicalRect::new(0.0, 0.0, 200.0, 120.0));
}

// `border: 0` is the classic reset over a user-agent border. The shorthand
// must set the border WIDTH (not be misread as a color) and reset style and
// color, so the used border size becomes zero.
#[test]
fn border_zero_shorthand_removes_a_earlier_border() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><input id='q'></body>",
        "html, body { display:block; margin:0 } input { display:inline-block; width:100px; height:30px; box-sizing:border-box; border:1px solid #888; border-style:solid } #q { border:0 }",
        400.0,
    );
    let input = find(&output.dom, "#q");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(input))
        .expect("input fragment");
    let FragmentKind::Box(geometry) = &fragment.kind else {
        panic!("expected box fragment")
    };
    assert_eq!(geometry.border.top, 0.0);
    assert_eq!(geometry.border.right, 0.0);
    assert_eq!(geometry.border.bottom, 0.0);
    assert_eq!(geometry.border.left, 0.0);
    // Border-box sizing keeps the full 100px as content once borders drop.
    assert_eq!(geometry.content_rect.size.width, 100.0);
}

// CSS 2.1 §4.3.2: `em` lengths refer to the element's own computed font
// size, not the root font size.
#[test]
fn em_margins_resolve_against_the_element_font_size() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='t'></div></body>",
        "html, body, div { display:block; margin:0 } #t { font-size:20px; margin-left:0.5em; width:100px; height:10px }",
        400.0,
    );
    let target = find(&output.dom, "#t");
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(target))
        .expect("target fragment");
    // 0.5em at the element's 20px font size is 10px.
    assert_eq!(fragment.rect.origin.x, 10.0);
}

// A percentage font-size computes to pixels on the parent, and the child's
// em-based font-size compounds against that absolute inherited size.
#[test]
fn font_size_compounds_through_em_inheritance() {
    let (output, styles, layout) = pipeline(
        "<!doctype html><body><div id='p'><span id='c'>x</span></div></body>",
        "html, body, div, span { display:inline; margin:0 } #p { display:block; font-size:200% } #c { font-size:1.5em }",
        400.0,
    );
    // 200% of the 16px default is 32px on the parent.
    assert_eq!(
        styles
            .get(&find(&output.dom, "#p"))
            .and_then(|style| style.get("font-size"))
            .map(render_css::computed::ComputedValue::css_text),
        Some("32px")
    );
    // The child's `1.5em` compounds against that absolute inherited size.
    assert_eq!(
        styles
            .get(&find(&output.dom, "#c"))
            .and_then(|style| style.get("font-size"))
            .map(render_css::computed::ComputedValue::css_text),
        Some("48px")
    );
    // The text laid out inside the span uses the compounded size.
    let span = find(&output.dom, "#c");
    let text_node = output.dom.children(span).expect("span text child")[0];
    let fragment = layout
        .fragments
        .iter()
        .find(|fragment| {
            fragment.source == Some(text_node) && matches!(fragment.kind, FragmentKind::Text(_))
        })
        .expect("child text fragment");
    let FragmentKind::Text(text_data) = &fragment.kind else {
        panic!("expected text fragment")
    };
    assert_eq!(text_data.font_size, 48.0);
}

// The real-world media-cover card: the positioned ancestor gets its height
// from a STATIC wrapper's `padding-top`, and the absolutely positioned fill
// box sits deeper, wrapped in that static box. Its `height: 100%` must
// resolve against the positioning ancestor's eventual padding box (carried
// through the static wrapper), never the ancestor's provisional zero height.
#[test]
fn absolute_fill_resolves_height_through_static_padding_top_wrappers() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body>\
         <div id=ancestor><div id=wrapper><div id=fill></div></div></div>\
         </body>",
        "html, body, div { display:block; margin:0 } \
         #ancestor { position:relative; width:282px } \
         #wrapper { padding-top:56.25% } \
         #fill { position:absolute; inset:0; width:100%; height:100% }",
        600.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("cover fragment")
            .rect
    };
    assert_eq!(rect("#wrapper").size.height, 282.0 * 0.5625);
    let fill = rect("#fill");
    assert_eq!(fill.size.width, 282.0);
    assert!((fill.size.height - 282.0 * 0.5625).abs() < 0.01);
    assert_eq!(fill.origin.y, rect("#wrapper").origin.y);
}

// Zhihu signin centering: a full-viewport flex column with a flex:1 middle
// section that centers the card both axes (align-items/justify-content).
#[test]
fn flex_column_centering_centers_the_login_card() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body>\
         <div id=home><div id=content><div id=card></div></div></div>\
         </body>",
        "html, body, div { display:block; margin:0 } \
         #home { display:flex; flex-direction:column; height:100vh } \
         #content { flex:1 1; display:flex; flex-direction:column; align-items:center; justify-content:center; min-height:688px } \
         #card { display:flex; width:733px }",
        1180.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("card fragment")
            .rect
    };
    let card = rect("#card");
    assert_eq!(card.size.width, 733.0);
    // align-items:center centers the card horizontally...
    assert_eq!(card.origin.x, (1180.0 - 733.0) / 2.0);
    // ...and justify-content:center centers it within the flex item's used
    // main size, which `min-height:688px` lifts above the 600px viewport.
    assert_eq!(card.origin.y, (688.0 - card.size.height) / 2.0);
}
// A definite main-axis minimum is not just a shrink floor: it clamps the
// item's hypothetical main size before free space is distributed. A sign-in
// column declared `height: calc(100% - 42px); min-height: 688px` and was
// already exactly 684px tall, so the free space was zero and the old
// shrink-only floor allowed it to collapse to 372px; the footer then painted
// over the social icons.
#[test]
fn a_definite_flex_item_minimum_is_applied_without_a_shrink_need() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body>\
         <div id=home><div id=content></div><div id=footer></div></div>\
         </body>",
        "html, body, div { display:block; margin:0 } \
         #home { display:flex; flex-direction:column; height:600px; overflow:auto } \
         #content { height:calc(100% - 42px); min-height:688px } \
         #footer { height:100px }",
        1180.0,
    );
    let fragment_for = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("fragment")
            .rect
    };
    let content = fragment_for("#content");
    let footer = fragment_for("#footer");
    assert_eq!(content.size.height, 688.0);
    assert_eq!(footer.origin.y, 688.0);
    assert_eq!(footer.size.height, 100.0);
}

#[test]
fn a_block_inside_an_inline_is_laid_out_as_a_block_between_the_two_halves() {
    // §9.2.1.1: the enclosing inline box is broken around the block-level box,
    // so the two runs of text become line boxes on either side of a real block
    // box rather than one line with the block missing from it.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><p id='p'>before<span id='box'></span>after</p></body>",
        "html, body { display: block; margin: 0; padding: 0 } p { display: inline } \
         #box { display: block; width: 40px; height: 10px }",
        400.0,
    );
    let dom = &output.dom;
    let box_rect = fragment(&layout, find(dom, "#box")).rect;
    // The block has the box it asked for, on the band between the two lines.
    assert!((box_rect.origin.x - 0.0).abs() < 0.01, "{box_rect:?}");
    assert!((box_rect.origin.y - 19.2).abs() < 0.01, "{box_rect:?}");
    assert!((box_rect.size.width - 40.0).abs() < 0.01, "{box_rect:?}");
    assert!((box_rect.size.height - 10.0).abs() < 0.01, "{box_rect:?}");

    // Each run of text is a line box of its own: "before" above the block and
    // "after" below it, not one line reading "beforeafter" beside a void.
    let text = |needle: &str| {
        layout
            .fragments
            .iter()
            .find_map(|fragment| match &fragment.kind {
                FragmentKind::Text(text) if text.text.contains(needle) => Some(fragment.rect),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no text fragment containing {needle:?}"))
    };
    let before = text("before");
    let after = text("after");
    assert!((before.origin.y - 0.0).abs() < 0.01, "{before:?}");
    assert!((after.origin.y - 29.2).abs() < 0.01, "{after:?}");
    // The line boxes are full width, so "after" starts at the left edge rather
    // than where "before" ended.
    assert!((after.origin.x - 0.0).abs() < 0.01, "{after:?}");

    // 19.2 of line, then the 10px block, then 19.2 of line.
    let body = fragment(&layout, find(dom, "body")).rect;
    assert!((body.size.height - 48.4).abs() < 0.01, "{body:?}");
}

#[test]
fn the_same_class_gets_the_same_box_as_a_direct_child_of_a_block() {
    // The control for the test above: the element is not special, and the only
    // thing that changed for it is where the block container sits.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><p id='p'>before<span id='box'></span>after</p>\
           <div id='side'><span id='side-box'></span></div></body>",
        "html, body, div { display: block; margin: 0; padding: 0 } p { display: inline } \
         #box, #side-box { display: block; width: 40px; height: 10px }",
        400.0,
    );
    let dom = &output.dom;
    let inline_box = fragment(&layout, find(dom, "#box")).rect;
    let side_box = fragment(&layout, find(dom, "#side-box")).rect;
    assert!(
        (inline_box.size.width - side_box.size.width).abs() < 0.01
            && (inline_box.size.height - side_box.size.height).abs() < 0.01,
        "{inline_box:?} {side_box:?}"
    );
}

fn collect_paint_order(
    layout: &crate::solver::LayoutOutput,
    id: crate::fragment::FragmentId,
    order: &mut Vec<NodeId>,
) {
    if let Some(fragment) = layout.fragments.get(id) {
        if let Some(source) = fragment.source {
            order.push(source);
        }
        for child in &fragment.children {
            collect_paint_order(layout, *child, order);
        }
    }
}

#[test]
fn an_in_flow_wrapper_does_not_float_above_later_siblings_because_of_a_fixed_descendant() {
    // Bing's homepage is two in-flow blocks. The first holds a fixed header
    // (`z-index: 6`), the second holds the fixed search box (`z-index: 3`).
    // Propagating the header's z-index to the first block made that whole
    // block — including its full-viewport background — paint after the second
    // block, hiding the search box.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='first'><div id='header'></div></div>\
         <div id='second'><div id='search'></div></div></body>",
        "html, body, div { display: block; margin: 0; padding: 0 }\
         #first { height: 600px; background: #555 } #second { height: 600px }\
         #header { position: fixed; z-index: 6 } #search { position: fixed; z-index: 3 }",
        400.0,
    );
    let dom = &output.dom;
    let mut order = Vec::new();
    collect_paint_order(&layout, layout.fragments.root(), &mut order);
    let first = order.iter().position(|node| *node == find(dom, "#first"));
    let second = order.iter().position(|node| *node == find(dom, "#second"));
    assert!(
        first < second,
        "in-flow siblings stay in source order; only their positioned descendants join a later layer"
    );
}

#[test]
fn container_units_use_their_own_axis_container_and_the_viewport_fallback() {
    let output = parse_document(
        "<!doctype html><body>\
           <div id='outer'><div id='inner'><div id='child'></div></div></div>\
           <div id='orphan'></div>\
         </body>",
    );
    let sheet = parse_stylesheet(
        "html, body, div { display: block; margin: 0; padding: 0 }\
         #outer { width: 400px; height: 300px }\
         #inner { width: 200px; height: 100px }\
         #child { width: 10cqmin; height: 10cqmax }\
         #orphan { width: 10cqw; height: 10cqh }",
    );
    let styles = compute_document_styles(
        &output.dom,
        &[CascadeInput {
            sheet: &sheet,
            origin: CascadeOrigin::Author,
        }],
        &PropertyRegistry::standard_baseline(),
        &ComputationLimits::default(),
        &MatchContext::default(),
    );
    let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
    let outer = find(&output.dom, "#outer");
    let inner = find(&output.dom, "#inner");
    let child = find(&output.dom, "#child");
    let orphan = find(&output.dom, "#orphan");
    let containers = ContainerContext {
        containers: [
            (
                outer,
                ContainerGeometry {
                    container_type: ContainerType::Size,
                    names: Vec::new(),
                    width: 400.0,
                    height: 300.0,
                    font_size: 16.0,
                },
            ),
            (
                inner,
                ContainerGeometry {
                    container_type: ContainerType::InlineSize,
                    names: Vec::new(),
                    width: 200.0,
                    height: 100.0,
                    font_size: 16.0,
                },
            ),
        ]
        .into_iter()
        .collect(),
        viewport_width: 800.0,
        viewport_height: 600.0,
        root_font_size: 16.0,
    };
    let layout = layout_formatting_tree_with_containers(
        &output.dom,
        &formatting,
        &styles,
        LayoutOptions {
            viewport: crate::PhysicalSize {
                width: 800.0,
                height: 600.0,
            },
            ..LayoutOptions::default()
        },
        &SimpleTextMeasurer,
        Some(&containers),
    );

    let size = |node| match &fragment(&layout, node).kind {
        FragmentKind::Box(geometry) => geometry.content_rect.size,
        FragmentKind::Text(_) => panic!("expected a box for the queried element"),
    };
    // `cqmin` reads the inline-size container (200px) and `cqmax` the outer
    // size container (300px): the two axes may come from different ancestors.
    assert_eq!(
        size(child),
        crate::PhysicalSize {
            width: 20.0,
            height: 30.0
        }
    );
    // With no eligible ancestor, §5.1 falls back to the small viewport size.
    assert_eq!(
        size(orphan),
        crate::PhysicalSize {
            width: 80.0,
            height: 60.0
        }
    );
}

#[test]
fn size_containment_zeroes_content_determined_height() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body>\
           <div id='size'><div class='content'></div></div>\
           <div id='inline'><div class='content'></div></div>\
         </body>",
        "html, body, div { display:block; margin:0 }\
         #size { container-type: size } #inline { container-type: inline-size }\
         .content { height: 40px }",
        200.0,
    );
    // CSS Containment 3 §3: size containment makes the intrinsic block size
    // zero, so the auto height ignores the 40px child and the child overflows.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#size"))
            .rect
            .size
            .height,
        0.0
    );
    // `inline-size` only contains the inline axis; the block axis still sizes
    // to the content.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#inline"))
            .rect
            .size
            .height,
        40.0
    );
}

#[test]
fn explicit_containment_fallback_sizes_content_without_forcing_normal_elements() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='parent'><div id='intrinsic'><div class='child'></div></div></div><div id='fixed'><div class='child'></div></div><div id='normal'><div class='child'></div></div><div id='inline'><div class='child'></div></div><div id='hidden'><div class='child'></div></div></body>",
        "html, body, div { display:block; margin:0 } .child { width: 200px; height: 40px }
         #parent { width:max-content }
         #intrinsic { contain:size; contain-intrinsic-size: 55px 66px; border: 2px solid }
         #fixed { contain:size; contain-intrinsic-size: 55px 66px; width:30px; height:25px }
         #normal { contain-intrinsic-size: 55px 66px; width:max-content }
         #inline { contain:inline-size; contain-intrinsic-size: 60px 100px; width:min-content }
         #hidden { content-visibility:hidden; contain-intrinsic-size: 40px 50px; width:max-content }",
        300.0,
    );
    let size = |selector| fragment(&layout, find(&output.dom, selector)).rect.size;
    assert_eq!(size("#parent").width, 59.0);
    assert_eq!(
        (size("#intrinsic").width, size("#intrinsic").height),
        (59.0, 70.0)
    );
    assert_eq!((size("#fixed").width, size("#fixed").height), (30.0, 25.0));
    assert_eq!(
        (size("#normal").width, size("#normal").height),
        (200.0, 40.0)
    );
    assert_eq!(
        (size("#inline").width, size("#inline").height),
        (60.0, 40.0)
    );
    assert_eq!(
        (size("#hidden").width, size("#hidden").height),
        (40.0, 50.0)
    );
}

#[test]
fn size_containment_keeps_specified_height_aspect_ratio_and_min_height() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body>\
           <div id='aspect'><div class='content'></div></div>\
           <div id='minimum'><div class='content'></div></div>\
           <div id='fixed'><div class='content'></div></div>\
         </body>",
        "html, body, div { display:block; margin:0 }\
         .content { height: 40px }\
         #aspect { container-type: size; width: 100px; aspect-ratio: 2 / 1 }\
         #minimum { container-type: size; min-height: 30px }\
         #fixed { container-type: size; height: 25px }",
        200.0,
    );
    // Size containment only makes the *intrinsic* block size zero; a specified
    // height, an aspect-ratio-derived height, and min/max constraints remain.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#aspect"))
            .rect
            .size
            .height,
        50.0
    );
    assert_eq!(
        fragment(&layout, find(&output.dom, "#minimum"))
            .rect
            .size
            .height,
        30.0
    );
    assert_eq!(
        fragment(&layout, find(&output.dom, "#fixed"))
            .rect
            .size
            .height,
        25.0
    );
}

#[test]
fn container_type_contains_floats_like_a_flow_root() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='container'><div id='float'></div></div></body>",
        "html, body, div { display:block; margin:0 }\
         #container { container-type: inline-size }\
         #float { float:left; width:50px; height:35px }",
        200.0,
    );
    // CSS Containment 3 §3: both container types apply layout containment,
    // which makes the box an independent formatting context, so the float
    // contributes to its auto height instead of escaping into the parent.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#container"))
            .rect
            .size
            .height,
        35.0
    );
}

#[test]
fn inline_size_containment_zeroes_intrinsic_inline_size_but_keeps_specified_width() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='host'>\
           <span id='auto'>wide text</span>\
           <span id='fixed'>wide text</span>\
         </div></body>",
        "html, body, div { display:block; margin:0 }\
         #host { width: 300px }\
         span { display:inline-block; container-type: inline-size }\
         #fixed { width: 80px }",
        300.0,
    );
    // CSS Containment 3 §3: an auto width measures as if the box were empty,
    // so the shrink-to-fit inline-block contributes no inline size.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#auto"))
            .rect
            .size
            .width,
        0.0
    );
    // A specified width is not an intrinsic contribution and stays in use.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#fixed"))
            .rect
            .size
            .width,
        80.0
    );
}

#[test]
fn layout_containment_makes_a_static_box_the_containing_block_for_absolute_children() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='container'><div id='child'></div></div></body>",
        "html, body, div { display:block; margin:0 }\
         #container { contain: layout; margin-left:50px; width:200px; height:100px }\
         #child { position:absolute; left:10px; top:10px; width:5px; height:5px }",
        400.0,
    );
    let child = fragment(&layout, find(&output.dom, "#child"));
    // CSS Containment 2 §3.3: layout containment makes the static container
    // the containing block for absolutely positioned descendants, so
    // `left:10px` resolves against the container's padding box at x=50.
    assert_eq!(child.rect.origin.x, 60.0);
    assert_eq!(child.rect.origin.y, 10.0);

    // Without containment the same markup resolves `left` against the initial
    // containing block, proving the assertion above observes containment.
    let (plain_output, _, plain) = pipeline(
        "<!doctype html><body><div id='container'><div id='child'></div></div></body>",
        "html, body, div { display:block; margin:0 }\
         #container { margin-left:50px; width:200px; height:100px }\
         #child { position:absolute; left:10px; top:10px; width:5px; height:5px }",
        400.0,
    );
    assert_eq!(
        fragment(&plain, find(&plain_output.dom, "#child"))
            .rect
            .origin
            .x,
        10.0
    );
}

#[test]
fn paint_containment_also_makes_a_static_box_the_containing_block() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='container'><div id='child'></div></div></body>",
        "html, body, div { display:block; margin:0 }\
         #container { contain: paint; margin-left:50px; width:200px; height:100px }\
         #child { position:absolute; left:10px; top:10px; width:5px; height:5px }",
        400.0,
    );
    // CSS Containment 2 §3.5: paint containment establishes an absolute
    // positioning containing block just like layout containment.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#child")).rect.origin.x,
        60.0
    );
}

#[test]
fn container_type_does_not_establish_a_positioning_containing_block() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='container'><div id='child'></div></div></body>",
        "html, body, div { display:block; margin:0 }\
         #container { container-type: size; margin-left:50px; width:200px; height:100px }\
         #child { position:absolute; left:10px; top:10px; width:5px; height:5px }",
        400.0,
    );
    // CSS Conditional 5 §5.1: container-type establishes an independent
    // formatting context and size containment, but unlike `contain: layout`
    // it is not a positioning containing block. The absolute child therefore
    // still resolves against the initial containing block.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#child")).rect.origin.x,
        10.0
    );
}

#[test]
fn layout_containment_makes_a_static_box_the_containing_block_for_fixed_children() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='container'><div id='child'></div></div></body>",
        "html, body, div { display:block; margin:0 }\
         #container { contain: layout; margin-left:50px; width:200px; height:100px }\
         #child { position:fixed; left:10px; top:10px; width:5px; height:5px }",
        400.0,
    );
    // CSS Containment 2 §3.3: layout containment establishes a fixed
    // positioning containing block, so fixed descendants resolve against the
    // containment box rather than the viewport.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#child")).rect.origin.x,
        60.0
    );

    let (plain_output, _, plain) = pipeline(
        "<!doctype html><body><div id='container'><div id='child'></div></div></body>",
        "html, body, div { display:block; margin:0 }\
         #container { margin-left:50px; width:200px; height:100px }\
         #child { position:fixed; left:10px; top:10px; width:5px; height:5px }",
        400.0,
    );
    assert_eq!(
        fragment(&plain, find(&plain_output.dom, "#child"))
            .rect
            .origin
            .x,
        10.0
    );
}

#[test]
fn absolutely_positioned_inline_link_does_not_add_a_phantom_header_line() {
    // A right-aligned absolute link inside an inline run: CSS Display 3 §2.7
    // blockifies it, and CSS Position 3 §3.5.3 keeps the static position of the
    // inline box it would have generated. It must not consume inline width or
    // add a second line to the header.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><header id='head'><span id='brand'>Brand</span>\
         <a id='link'><span id='badge'></span></a><span id='tail'>Tail</span></header></body>",
        "html, body, header, span, a { display:block; margin:0 } \
         header { position:relative; width:400px; line-height:20px } \
         #brand, #tail { display:inline } \
         #link { display:inline; position:absolute; right:10px; top:4px } \
         #badge { display:inline-block; width:30px; height:20px }",
        400.0,
    );
    let head = fragment(&layout, find(&output.dom, "#head")).rect;
    assert_eq!(head.size.height, 20.0, "the absolute link added a line box");

    let link = fragment(&layout, find(&output.dom, "#link")).rect;
    assert_eq!(link.origin.x, 400.0 - 10.0 - 30.0);
    assert_eq!(link.origin.y, 4.0);
    assert_eq!(link.size.width, 30.0);
    assert_eq!(link.size.height, 20.0);

    let tail = layout
        .fragments
        .iter()
        .find(|fragment| matches!(&fragment.kind, FragmentKind::Text(data) if data.text == "Tail"))
        .expect("tail text fragment");
    assert_eq!(
        tail.rect.origin.x, 40.0,
        "the absolute link consumed inline space before the tail"
    );
}

#[test]
fn fixed_inline_does_not_add_a_phantom_header_line() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><header id='head'><span id='brand'>Brand</span>\
         <a id='link'><span id='badge'></span></a><span id='tail'>Tail</span></header></body>",
        "html, body, header, span, a { display:block; margin:0 } \
         header { position:relative; width:400px; line-height:20px } \
         #brand, #tail { display:inline } \
         #link { display:inline; position:fixed; right:10px; top:4px } \
         #badge { display:inline-block; width:30px; height:20px }",
        800.0,
    );
    let head = fragment(&layout, find(&output.dom, "#head")).rect;
    assert_eq!(head.size.height, 20.0, "the fixed link added a line box");

    let link = fragment(&layout, find(&output.dom, "#link")).rect;
    assert_eq!(link.origin.x, 800.0 - 10.0 - 30.0);
    assert_eq!(link.origin.y, 4.0);
    let tail = layout
        .fragments
        .iter()
        .find(|fragment| matches!(&fragment.kind, FragmentKind::Text(data) if data.text == "Tail"))
        .expect("tail text fragment");
    assert_eq!(tail.rect.origin.x, 40.0);
}

#[test]
fn an_out_of_flow_inline_uses_its_inline_static_position_when_insets_are_auto() {
    // CSS Position 3 §3.5.3: both-auto insets align the box to the line its
    // hypothetical inline box would have occupied, without adding to the line.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><header id='head'><span id='brand'>Brand</span>\
         <a id='link'><span id='badge'></span></a><span id='tail'>Tail</span></header></body>",
        "html, body, header, span, a { display:block; margin:0 } \
         header { position:relative; width:400px; line-height:20px } \
         #brand, #tail { display:inline } \
         #link { display:inline; position:absolute } \
         #badge { display:inline-block; width:30px; height:20px }",
        400.0,
    );
    let link = fragment(&layout, find(&output.dom, "#link")).rect;
    assert_eq!(link, PhysicalRect::new(40.0, 0.0, 30.0, 20.0));
    let tail = layout
        .fragments
        .iter()
        .find(|fragment| matches!(&fragment.kind, FragmentKind::Text(data) if data.text == "Tail"))
        .expect("tail text fragment");
    assert_eq!(tail.rect.origin.x, 40.0);
    assert_eq!(
        fragment(&layout, find(&output.dom, "#head"))
            .rect
            .size
            .height,
        20.0
    );
}

#[test]
fn an_out_of_flow_inline_with_opposing_insets_stretches_to_the_inset_modified_block() {
    // CSS Position 3 §3.5: an absolute box sizes against its inset-modified
    // containing block; the inline solver must not force shrink-to-fit.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><header id='head'><span id='brand'>Brand</span>\
         <a id='link'></a></header></body>",
        "html, body, header, span, a { display:block; margin:0 } \
         header { position:relative; width:400px; line-height:20px } \
         #brand { display:inline } \
         #link { display:inline; position:absolute; left:20px; right:10px; top:0; height:20px }",
        400.0,
    );
    let link = fragment(&layout, find(&output.dom, "#link")).rect;
    assert_eq!(link, PhysicalRect::new(20.0, 0.0, 370.0, 20.0));
    assert_eq!(
        fragment(&layout, find(&output.dom, "#head"))
            .rect
            .size
            .height,
        20.0
    );
}

#[test]
fn an_out_of_flow_inline_does_not_size_its_shrink_to_fit_parent() {
    // The only child is an absolutely positioned inline: it generates a box,
    // but no line box and no intrinsic contribution.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='chip'><a id='link'><span id='badge'></span></a></div></body>",
        "html, body, div, a, span { display:block; margin:0 } \
         #chip { display:inline-block; position:relative; line-height:20px } \
         #link { display:inline; position:absolute; left:0; top:0 } \
         #badge { display:inline-block; width:30px; height:20px }",
        800.0,
    );
    let chip = fragment(&layout, find(&output.dom, "#chip")).rect;
    assert_eq!(chip.size.width, 0.0);
    assert_eq!(chip.size.height, 0.0);

    let link = fragment(&layout, find(&output.dom, "#link")).rect;
    assert_eq!(link, PhysicalRect::new(0.0, 0.0, 30.0, 20.0));
}

#[test]
fn an_out_of_flow_inline_between_inline_blocks_keeps_the_inline_run_together() {
    // The same sequence as
    // `absolutely_positioned_inline_child_does_not_contribute_to_shrink_to_fit_width`,
    // but with `display:inline` instead of `display:inline-block`: blockifying
    // the absolute box must not split the logo/form run into separate anonymous
    // blocks, so the shrink-to-fit width stays 100 + 10 + 50.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='search'><div id='logo'></div><div id='toggle'></div><div id='form'></div></div></body>",
        "html, body { display:block; margin:0 } \
         #search { display:block; position:absolute; left:0; top:0; line-height:20px } \
         #logo { display:inline-block; width:100px; height:20px; margin-right:10px } \
         #toggle { position:absolute; display:inline; left:0; width:30px; height:20px } \
         #form { display:inline-block; width:50px; height:20px }",
        800.0,
    );
    let search = fragment(&layout, find(&output.dom, "#search")).rect;
    assert_eq!(search.size.width, 160.0);
    assert_eq!(search.size.height, 20.0);

    let form = fragment(&layout, find(&output.dom, "#form")).rect;
    assert_eq!(form.origin.x, 110.0, "the inline run was split");
    let toggle = fragment(&layout, find(&output.dom, "#toggle")).rect;
    assert_eq!(toggle, PhysicalRect::new(0.0, 0.0, 30.0, 20.0));
}

#[test]
fn a_static_inline_between_two_inline_blocks_still_participates_in_the_line() {
    // The in-flow control for the two tests above: `position:static` keeps the
    // inline in the sequence, between the brand and the tail.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><header id='head'><span id='brand'>Brand</span>\
         <a id='link'><span id='badge'></span></a><span id='tail'>Tail</span></header></body>",
        "html, body, header, span, a { display:block; margin:0 } \
         header { position:relative; width:400px; line-height:20px } \
         #brand, #tail { display:inline } \
         #link { display:inline } \
         #badge { display:inline-block; width:30px; height:20px }",
        400.0,
    );
    let head = fragment(&layout, find(&output.dom, "#head")).rect;
    assert_eq!(head.size.height, 20.0);

    let badge = fragment(&layout, find(&output.dom, "#badge")).rect;
    assert_eq!(badge.origin.x, 40.0);
    let tail = layout
        .fragments
        .iter()
        .find(|fragment| matches!(&fragment.kind, FragmentKind::Text(data) if data.text == "Tail"))
        .expect("tail text fragment");
    assert_eq!(tail.rect.origin.x, 70.0);
}

#[test]
fn layout_containment_contains_floats_like_a_flow_root() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='container'><div id='float'></div></div></body>",
        "html, body, div { display:block; margin:0 }\
         #container { contain: layout }\
         #float { float:left; width:50px; height:35px }",
        200.0,
    );
    // CSS Containment 2 §3.3: a layout containment box is an independent
    // formatting context, so the float contributes to its auto height.
    assert_eq!(
        fragment(&layout, find(&output.dom, "#container"))
            .rect
            .size
            .height,
        35.0
    );
}

/// CSS 2.1 §10.3.7/§10.6.4: `auto` insets use the static position, which is
/// the parent's flow position. A flex container's content edge sits below its
/// `padding-top`; the padding box of an outer positioned ancestor is only the
/// reference for explicit insets, never the fallback static position.
#[test]
fn absolute_flex_child_static_position_starts_at_the_content_edge() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body>\
         <div id='header'><div id='group'><div id='search'></div></div></div>\
         </body>",
        "html, body, div { display:block; margin:0 } \
         #header { position:relative; height:120px } \
         #group { display:flex; padding-top:10px; height:52px } \
         #search { position:absolute; width:100px; height:20px }",
        400.0,
    );
    let rect = |selector| {
        layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(find(&output.dom, selector)))
            .expect("fragment")
            .rect
    };
    assert_eq!(rect("#group").origin.y, 0.0);
    assert_eq!(rect("#group").size.height, 62.0);
    assert_eq!(rect("#search").origin.y, 10.0);
}

#[test]
fn flex_positioned_auto_insets_align_the_margin_box_inside_the_content_box() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='outer'><div id='before'></div><div id='flex'><div id='auto'><div id='fixed'></div><div id='nested'></div></div><div id='left'></div><div id='top'></div><div id='both'></div><div id='auto-margin'></div></div></div></body>",
        "html,body,div { display:block; margin:0; padding:0 } #outer { position:relative; width:400px; height:350px } #before { height:30px } #flex { display:flex; margin-left:40px; width:180px; height:140px; border:5px solid black; padding:15px; justify-content:center; align-items:center } #flex > div { position:absolute; width:20px; height:20px } #flex > #auto { width:60px; height:40px; margin:2px 4px 6px 8px } #left { left:10px; align-self:flex-end } #top { top:15px } #both { left:10px; top:15px } #auto-margin { margin:auto } #fixed { position:fixed; left:3px; top:4px; width:5px; height:5px } #nested { position:absolute; left:6px; top:7px; width:5px; height:5px }",
        400.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#flex"), PhysicalRect::new(40.0, 30.0, 220.0, 180.0));
    assert_eq!(rect("#auto"), PhysicalRect::new(122.0, 98.0, 60.0, 40.0));
    assert_eq!(rect("#left"), PhysicalRect::new(10.0, 170.0, 20.0, 20.0));
    assert_eq!(rect("#top"), PhysicalRect::new(140.0, 15.0, 20.0, 20.0));
    assert_eq!(rect("#both"), PhysicalRect::new(10.0, 15.0, 20.0, 20.0));
    assert_eq!(
        rect("#auto-margin"),
        PhysicalRect::new(140.0, 110.0, 20.0, 20.0)
    );
    // A viewport-fixed descendant must not move with its aligned ancestor;
    // an absolute descendant is positioned against that ancestor and moves.
    assert_eq!(rect("#fixed"), PhysicalRect::new(3.0, 4.0, 5.0, 5.0));
    assert_eq!(rect("#nested"), PhysicalRect::new(128.0, 105.0, 5.0, 5.0));
}

#[test]
fn flex_positioned_auto_insets_follow_logical_and_reversed_flex_axes() {
    for (declarations, x, y) in [
        (
            "direction:rtl; flex-direction:row-reverse; flex-wrap:wrap-reverse; justify-content:flex-start; align-items:flex-end",
            0.0,
            0.0,
        ),
        (
            "direction:rtl; flex-direction:row-reverse; flex-wrap:wrap-reverse; justify-content:start; align-items:flex-start",
            80.0,
            60.0,
        ),
        (
            "direction:rtl; flex-direction:column-reverse; justify-content:end; align-items:center",
            40.0,
            60.0,
        ),
        (
            "justify-content:space-between; align-items:center",
            0.0,
            30.0,
        ),
        (
            "justify-content:space-around; align-items:stretch",
            40.0,
            0.0,
        ),
        (
            "justify-content:space-evenly; align-items:center",
            40.0,
            30.0,
        ),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='flex'><div id='child'></div></div></body>",
            &format!(
                "html,body,div {{ display:block; margin:0 }} #flex {{ display:flex; position:relative; width:100px; height:80px; {declarations} }} #child {{ position:absolute; width:20px; height:20px }}"
            ),
            200.0,
        );
        assert_eq!(
            fragment(&layout, find(&output.dom, "#child")).rect,
            PhysicalRect::new(x, y, 20.0, 20.0),
            "{declarations}"
        );
    }
}

/// A hot-search row is made of inline-flex links (text inside each atomic
/// box) followed by an inline-block badge. There is no direct text run in the
/// line, so the highest atomic baseline defines the row baseline; the badge
/// must sit its own text baseline on that line instead of at the row's top.
#[test]
fn inline_block_badge_baseline_aligns_on_an_atomic_only_line() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='row'>\
           <a class='item' href='#'>headline</a><span class='badge'>hot</span>\
         </div></body>",
        "html, body, div { display:block; margin:0 } \
         #row { width:600px; height:23px; overflow:hidden; font-size:13px; line-height:23px } \
         .item { display:inline-flex; align-items:center; font-size:13px; line-height:23px } \
         .badge { display:inline-block; position:relative; top:-1px; width:16px; height:16px; \
                  line-height:16px; font-size:12px; background:#ff9812 }",
        800.0,
    );
    let baseline = |needle: &str| {
        layout
            .fragments
            .iter()
            .find_map(|fragment| match &fragment.kind {
                FragmentKind::Text(text) if text.text.contains(needle) => Some(text.baseline),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no text fragment for {needle:?}"))
    };
    let row = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, "#row")))
        .expect("row fragment")
        .rect;
    let badge = layout
        .fragments
        .iter()
        .find(|fragment| fragment.source == Some(find(&output.dom, ".badge")))
        .expect("badge fragment")
        .rect;

    assert!((baseline("hot") - baseline("headline")).abs() < 0.01);
    // 23px line around 13px text: (23 - 15.2) / 2 + 10.4 = 14.3px baseline;
    // the 16px badge's own 12px line puts its baseline at 11.2px from its top.
    assert!((badge.origin.y - 3.8).abs() < 0.01, "{badge:?}");
    assert!(
        (badge.origin.y + badge.size.height - 19.8).abs() < 0.01,
        "{badge:?}"
    );
    assert!(badge.origin.y > row.origin.y);
    assert!(badge.origin.y + badge.size.height < row.origin.y + row.size.height + 1.0);
}

#[test]
fn legacy_text_alignment_applies_to_block_descendants_without_overriding_auto_margins() {
    let (parsed, _, layout) = pipeline(
        "<!doctype html><main><center><form><table id='table'><tr><td>A</td></tr></table>\
         <div id='block'></div><div id='auto'></div><div align='left' id='own'></div>\
         </form></center><section id='normal'><div id='css'></div></section>\
         <section id='right'><div id='right-child'></div></section>\
         <section id='rtl'><div id='rtl-child'></div></section></main>",
        "html,body,main,center,form,section,div {display:block;margin:0}\
         center{text-align:-webkit-center} table{display:table;width:300px}\
         tr{display:table-row} td{display:table-cell} div{width:200px;height:20px}\
         #auto{margin-left:auto} #own{text-align:-webkit-left}\
         #normal{text-align:center} #right{text-align:-webkit-right}\
         #rtl{direction:rtl;text-align:-webkit-left}",
        600.0,
    );
    for (selector, x) in [
        ("#table", 150.0),
        ("#block", 200.0),
        ("#auto", 400.0),
        ("#own", 0.0),
        ("#css", 0.0),
        ("#right-child", 400.0),
        ("#rtl-child", 0.0),
    ] {
        let rect = fragment(&layout, find(&parsed.dom, selector)).rect;
        assert_eq!(rect.origin.x, x, "{selector}: {rect:?}");
    }
}

#[test]
fn flex_column_percent_replaced_descendants_stay_in_definite_player() {
    let (parsed, _, layout) = pipeline(
        "<!doctype html><body><div id=player><div id=area><div id=perch><div id=wrap><video id=video></video></div></div><canvas id=overlay></canvas></div></div></body>",
        "html,body,div,video,canvas{display:block;margin:0} #player{display:flex;flex-direction:column;width:679px;height:428px} #area{flex:1 1 0%;overflow:hidden} #perch,#wrap,video{width:100%;height:100%} #overlay{height:690px;width:10px}",
        1180.0,
    );
    for id in ["#player", "#area", "#perch", "#wrap", "#video"] {
        let rect = layout
            .fragments
            .reachable_fragments()
            .find(|fragment| fragment.source == Some(find(&parsed.dom, id)))
            .expect("final flex layout fragment")
            .rect;
        assert_eq!(rect, PhysicalRect::new(0.0, 0.0, 679.0, 428.0), "{id}");
    }
}

#[test]
fn flex_auto_main_minimum_is_zero_only_with_scrollable_computed_overflow() {
    for (overflow, expected) in [
        ("visible", 180.0),
        ("clip", 180.0),
        ("hidden", 100.0),
        ("auto", 100.0),
        ("scroll", 100.0),
    ] {
        let css = format!(
            "html,body,div{{display:block;margin:0}} #row{{display:flex;width:100px}} #item{{flex:1 1 0%;overflow:{overflow}}} #wide{{width:180px;height:180px}}"
        );
        let (parsed, _, layout) = pipeline(
            "<!doctype html><body><div id=row><div id=item><div id=wide></div></div></div></body>",
            &css,
            400.0,
        );
        assert_eq!(
            fragment(&layout, find(&parsed.dom, "#item"))
                .rect
                .size
                .width,
            expected,
            "row {overflow}"
        );
        let css = format!(
            "html,body,div{{display:block;margin:0}} #col{{display:flex;flex-direction:column;height:100px;width:100px}} #item{{flex:1 1 0%;overflow:{overflow}}} #tall{{height:180px}}"
        );
        let (parsed, _, layout) = pipeline(
            "<!doctype html><body><div id=col><div id=item><div id=tall></div></div></div></body>",
            &css,
            400.0,
        );
        assert_eq!(
            fragment(&layout, find(&parsed.dom, "#item"))
                .rect
                .size
                .height,
            expected,
            "column {overflow}"
        );
    }
}

#[test]
fn cyclic_replaced_height_is_intrinsic_not_viewport_height() {
    let (parsed, _, layout) = pipeline(
        "<!doctype html><body><div id=player><div id=item><div id=wrap><video id=video></video></div></div></div></body>",
        "html,body,div,video{display:block;margin:0} #player{display:flex;flex-direction:column;width:300px;height:200px} #item{flex:1 1 0%} #wrap,video{width:100%;height:100%}",
        400.0,
    );
    for id in ["#player", "#item", "#wrap", "#video"] {
        assert_eq!(
            layout
                .fragments
                .reachable_fragments()
                .find(|fragment| fragment.source == Some(find(&parsed.dom, id)))
                .expect("final flex layout fragment")
                .rect,
            PhysicalRect::new(0.0, 0.0, 300.0, 200.0),
            "{id}"
        );
    }
    let (parsed, _, layout) = pipeline(
        "<!doctype html><body><div id=auto><video id=video></video></div><div id=fixed><video id=half></video></div></body>",
        "html,body,div,video{display:block;margin:0} #auto,#fixed{display:flex;flex-direction:column;width:300px} #fixed{height:400px} #video{flex:1 1 0%;height:100%} #half{height:50%}",
        400.0,
    );
    let height = |id| {
        layout
            .fragments
            .reachable_fragments()
            .find(|fragment| fragment.source == Some(find(&parsed.dom, id)))
            .expect("final flex layout fragment")
            .rect
            .size
            .height
    };
    assert_eq!(height("#auto"), 150.0);
    assert_eq!(height("#video"), 150.0);
    assert_eq!(height("#fixed"), 400.0);
    assert_eq!(height("#half"), 200.0);
}

#[test]
fn flex_scrollable_auto_floor_survives_natural_measurement_and_ratio_limits() {
    for (declarations, expected_width, expected_height) in [
        ("overflow:hidden", 100.0, 100.0),
        ("overflow-x:clip;overflow-y:auto", 100.0, 100.0),
        ("overflow-x:auto;overflow-y:clip", 100.0, 100.0),
        (
            "overflow:hidden;min-width:130px;min-height:140px",
            130.0,
            140.0,
        ),
        ("overflow:clip", 180.0, 180.0),
    ] {
        let css = format!(
            "html,body,div{{display:block;margin:0}} #row{{display:flex;width:100px}} #col{{display:flex;flex-direction:column;width:100px;height:100px}} .item{{flex:1 1 auto;{declarations}}} .large{{width:180px;height:180px}}"
        );
        let (parsed, _, layout) = pipeline(
            "<!doctype html><body><div id=row><div id=width class=item><div class=large></div></div></div><div id=col><div id=height class=item><div class=large></div></div></div></body>",
            &css,
            400.0,
        );
        assert_eq!(
            fragment(&layout, find(&parsed.dom, "#width"))
                .rect
                .size
                .width,
            expected_width,
            "{declarations}"
        );
        assert_eq!(
            fragment(&layout, find(&parsed.dom, "#height"))
                .rect
                .size
                .height,
            expected_height,
            "{declarations}"
        );
    }

    let (parsed, _, layout) = pipeline(
        "<!doctype html><body><div id=col><div id=ratio></div></div></body>",
        "html,body,div{display:block;margin:0} #col{display:flex;flex-direction:column;width:180px;height:100px} #ratio{flex:1 1 auto;aspect-ratio:1;overflow:hidden}",
        400.0,
    );
    assert_eq!(
        fragment(&layout, find(&parsed.dom, "#ratio"))
            .rect
            .size
            .height,
        100.0
    );
}

#[test]
fn inline_replaced_percent_height_uses_real_block_containing_height() {
    let (parsed, _, layout) = pipeline(
        "<!doctype html><body><div id=player><div id=area><div id=perch><video id=video></video></div></div></div><div id=auto><video id=intrinsic></video></div><div id=zero><video id=collapsed></video></div></body>",
        "html,body,div{display:block;margin:0} video{display:inline-block;width:100%;height:100%} #player{display:flex;flex-direction:column;width:320px;height:220px} #area{flex:1 1 0%;overflow:hidden} #perch{height:100%} #auto{width:320px} #zero{width:320px;height:0}",
        640.0,
    );
    let height = |id| {
        let owner = find(&parsed.dom, id);
        layout
            .fragments
            .reachable_fragments()
            .find(|f| f.source == Some(owner))
            .expect("final box")
            .rect
            .size
            .height
    };
    assert_eq!(height("#area"), 220.0);
    assert_eq!(height("#perch"), 220.0);
    assert_eq!(
        height("#video"),
        220.0,
        "definite block height through inline wrapper"
    );
    assert_eq!(
        height("#intrinsic"),
        150.0,
        "indefinite percentage behaves as auto"
    );
    assert_eq!(height("#collapsed"), 0.0, "zero is a definite height");
}

#[test]
fn signed_flex_margin_grows_grid_descendants_at_final_column_height() {
    let html = "<!doctype html><body><div id='parent'><div id='grid'><div id='a'></div><div id='b'></div><div id='c'></div></div></div></body>";
    let css = "html,body{margin:0} #parent{display:flex;flex-direction:column;width:300px;height:638px;margin-top:52px} #grid{flex:1;min-height:0;margin-top:-52px;display:grid;grid-template-rows:minmax(0,1fr) minmax(52px,auto) minmax(0,1fr);grid-template-columns:1fr} #b{height:52px}";
    let (output, _, layout) = pipeline(html, css, 900.0);
    let rect = |selector| {
        let source = find(&output.dom, selector);
        layout
            .fragments
            .reachable_fragments()
            .find(|f| f.source == Some(source))
            .unwrap()
            .rect
    };
    assert_eq!(
        (rect("#grid").origin.y, rect("#grid").size.height),
        (0.0, 690.0)
    );
    assert_eq!((rect("#a").origin.y, rect("#a").size.height), (0.0, 319.0));
    assert_eq!((rect("#b").origin.y, rect("#b").size.height), (319.0, 52.0));
    assert_eq!(
        (rect("#c").origin.y, rect("#c").size.height),
        (371.0, 319.0)
    );
}

#[test]
fn signed_flex_margin_negative_outer_size_reserves_negative_space() {
    let html = "<!doctype html><body><div id='flex'><div id='a'><div id='inside'></div></div><div id='b'></div></div></body>";
    for (direction, dim, margin, min, max) in [
        ("row", "width", "margin-left", "min-width", "max-width"),
        ("column", "height", "margin-top", "min-height", "max-height"),
    ] {
        for margin_value in ["-50px", "-50%"] {
            let css = format!(
                "html,body{{margin:0}} #flex{{display:flex;flex-direction:{direction};width:100px;height:100px}} #a{{flex:0 0 20px;{min}:0;{max}:20px;{margin}:{margin_value};box-sizing:border-box;padding:5px;border:2px solid}} #inside{{display:block;{dim}:100%}} #b{{flex:1 1 0%;{min}:0}}"
            );
            let (output, _, layout) = pipeline(html, &css, 800.0);
            let rect = |selector| {
                let source = find(&output.dom, selector);
                layout
                    .fragments
                    .reachable_fragments()
                    .find(|f| f.source == Some(source))
                    .unwrap()
                    .rect
            };
            let main = |r: PhysicalRect| {
                if direction == "row" {
                    (r.origin.x, r.size.width)
                } else {
                    (r.origin.y, r.size.height)
                }
            };
            assert_eq!(main(rect("#a")), (-50.0, 20.0), "{direction}");
            assert_eq!(main(rect("#inside")), (-43.0, 6.0), "{direction}");
            assert_eq!(main(rect("#b")), (-30.0, 130.0), "{direction}");
        }
    }
}

#[test]
fn signed_flex_margin_negative_outer_sizes_control_wrap() {
    let html = "<!doctype html><body><div id='flex'><div id='a'></div><div id='b'></div><div id='c'></div></div></body>";
    for (direction, margin) in [("row", "margin-left"), ("column", "margin-top")] {
        let css = format!(
            "html,body{{margin:0}} #flex{{display:flex;flex-direction:{direction};flex-wrap:wrap;align-content:flex-start;width:100px;height:100px}} #flex>div{{flex:0 0 60px;width:20px;height:20px}} #flex>#a{{flex-basis:20px;{margin}:-50px}} #b,#c{{min-width:0;min-height:0}}"
        );
        let (output, _, layout) = pipeline(html, &css, 800.0);
        let rect = |selector| {
            let source = find(&output.dom, selector);
            layout
                .fragments
                .reachable_fragments()
                .find(|f| f.source == Some(source))
                .unwrap()
                .rect
        };
        let main = |r: PhysicalRect| {
            if direction == "row" {
                (r.origin.x, r.size.width)
            } else {
                (r.origin.y, r.size.height)
            }
        };
        assert_eq!(main(rect("#a")), (-50.0, 20.0), "{direction}");
        assert_eq!(main(rect("#b")), (-30.0, 60.0), "{direction}");
        assert_eq!(main(rect("#c")), (30.0, 60.0), "{direction}");
    }
}

#[test]
fn explicit_intrinsic_minimum_keeps_zero_basis_nested_flex_content() {
    let html = "<!doctype html><body><div id='outer'><div id='item'><div id='square'><div id='child'></div></div></div></div></body>";
    for keyword in ["min-content", "max-content"] {
        let css = format!(
            "html,body,div{{display:block;margin:0}} #outer{{display:flex;flex-direction:column;width:300px}} #item{{display:flex;flex-basis:0;min-height:{keyword}}} #child{{width:100px;height:100px}}"
        );
        let (output, _, layout) = pipeline(html, &css, 800.0);
        let rect = |selector| {
            let source = find(&output.dom, selector);
            layout
                .fragments
                .reachable_fragments()
                .find(|f| f.source == Some(source))
                .unwrap()
                .rect
        };
        assert_eq!(rect("#outer").size.height, 100.0, "{keyword}");
        assert_eq!(rect("#item").size.height, 100.0, "{keyword}");
        assert_eq!(rect("#square").size.height, 100.0, "{keyword}");
        assert_eq!(rect("#square").size.width, 100.0, "{keyword}");
    }
}

#[test]
fn explicit_intrinsic_flex_limits_override_basis_and_preferred_size() {
    let html = "<!doctype html><body><div id='outer'><div id='item'><div id='child'></div></div><div id='next'></div></div></body>";
    for (direction, dimension, margin) in [
        ("row", "width", "margin-left"),
        ("column", "height", "margin-top"),
    ] {
        for keyword in ["min-content", "max-content"] {
            for (constraint, basis, preferred, other) in
                [("min", 0, 20, "max"), ("max", 200, 200, "min")]
            {
                let other_value = if other == "min" { "0" } else { "none" };
                let css = format!(
                    "html,body,div{{display:block;margin:0}} #outer{{display:flex;flex-direction:{direction};width:300px;height:300px}} #item{{flex:0 0 {basis}px;{dimension}:{preferred}px;{constraint}-{dimension}:{keyword};{other}-{dimension}:{other_value};box-sizing:border-box;padding:5px;border:2px solid;{margin}:-20px}} #child{{width:100px;height:100px}} #next{{flex:0 0 10px;min-{dimension}:0}}"
                );
                let (output, _, layout) = pipeline(html, &css, 800.0);
                let rect = |selector| {
                    let source = find(&output.dom, selector);
                    layout
                        .fragments
                        .reachable_fragments()
                        .find(|f| f.source == Some(source))
                        .unwrap()
                        .rect
                };
                let main = |r: PhysicalRect| {
                    if direction == "row" {
                        (r.origin.x, r.size.width)
                    } else {
                        (r.origin.y, r.size.height)
                    }
                };
                assert_eq!(
                    main(rect("#item")),
                    (-20.0, 114.0),
                    "{direction} {constraint}-{dimension}:{keyword}"
                );
                assert_eq!(
                    main(rect("#child")),
                    (-13.0, 100.0),
                    "{direction} {constraint}-{dimension}:{keyword}"
                );
                assert_eq!(
                    main(rect("#next")),
                    (94.0, 10.0),
                    "{direction} {constraint}-{dimension}:{keyword}"
                );
            }
        }
    }
}

#[test]
fn grid_stretch_relayouts_flex_descendants_at_final_fractional_row_height() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='top'><div id='heading'></div></div><div id='middle'></div><div id='bottom'></div></div>",
        "html,body{margin:0} #grid{display:grid;grid-template-rows:1fr 50px 1fr;width:300px;height:300px} #top{display:flex;flex-direction:column;justify-content:flex-end;min-height:0;overflow:hidden} #heading{height:30px;position:sticky;top:0} #middle{height:50px}",
        300.0,
    );
    let top = fragment(&layout, find(&output.dom, "#top"));
    let heading = fragment(&layout, find(&output.dom, "#heading"));
    assert_eq!(top.rect, PhysicalRect::new(0.0, 0.0, 300.0, 125.0));
    assert_eq!(heading.rect, PhysicalRect::new(0.0, 95.0, 300.0, 30.0));
    assert_eq!(
        fragment(&layout, find(&output.dom, "#middle"))
            .rect
            .origin
            .y,
        125.0
    );
    assert_eq!(
        fragment(&layout, find(&output.dom, "#bottom"))
            .rect
            .origin
            .y,
        175.0
    );
    let reachable: Vec<_> = layout
        .fragments
        .reachable_fragments()
        .filter(|f| f.source == heading.source)
        .collect();
    assert_eq!(reachable, [heading]);
    let sticky: Vec<_> = layout.fragments.sticky_fragments().collect();
    assert_eq!(sticky.len(), 1);
    assert_eq!(sticky[0].0, heading.id);
    assert_eq!(sticky[0].1.containing_block.size.height, 125.0);
    assert!(layout.fragments.scrollport(top.id).is_some());
}

#[test]
fn grid_spanning_stretch_uses_area_margins_borders_and_max_height() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='item'><div id='child'></div></div></div></body>",
        "html,body,div{display:block;margin:0} #grid{display:grid;width:200px;height:150px;grid-template-rows:60px 80px;row-gap:10px} #item{grid-row:1 / 3;margin:5px 0;padding:5px;border:2px solid;box-sizing:border-box;max-height:100px} #child{height:50%}",
        200.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#item"), PhysicalRect::new(0.0, 5.0, 200.0, 100.0));
    assert_eq!(rect("#child"), PhysicalRect::new(7.0, 12.0, 186.0, 43.0));
}

#[test]
fn grid_item_percent_height_resolves_against_its_area_not_whole_grid() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='item'><div id='child'></div></div><div id='bottom'></div></div></body>",
        "html,body,div{display:block;margin:0} #grid{display:grid;width:200px;height:200px;grid-template-rows:1fr 120px} #item{height:50%;margin:3px 0 5px;padding:5px;border:2px solid;box-sizing:border-box} #child{height:50%}",
        200.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#item"), PhysicalRect::new(0.0, 3.0, 200.0, 40.0));
    assert_eq!(rect("#child"), PhysicalRect::new(7.0, 10.0, 186.0, 13.0));
    assert_eq!(rect("#bottom"), PhysicalRect::new(0.0, 80.0, 200.0, 120.0));
}

#[test]
fn grid_equal_natural_stretch_still_defines_percentage_descendants() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='grid'><div id='item'><div id='fixed'></div><div id='percent'></div></div></div></body>",
        "html,body,div{display:block;margin:0} #grid{display:grid;width:200px;height:100px;grid-template-rows:1fr} #item{min-height:0} #fixed{height:100px} #percent{height:50%}",
        200.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    assert_eq!(rect("#item"), PhysicalRect::new(0.0, 0.0, 200.0, 100.0));
    assert_eq!(rect("#percent"), PhysicalRect::new(0.0, 100.0, 200.0, 50.0));
}

#[test]
fn nested_flex_ratio_contributes_definite_height_to_auto_grid_track() {
    for (extra, icon_width, expected) in [
        ("", 20, 36.0),
        ("aspect-ratio:2", 20, 72.0),
        ("aspect-ratio:1/2", 20, 22.0),
        ("max-width:24px", 20, 24.0),
        ("max-height:25px", 20, 25.0),
        ("box-sizing:content-box;padding:0 3px", 20, 44.0),
        ("", 80, 82.0),
        ("min-width:0", 80, 36.0),
        ("overflow:hidden", 80, 36.0),
        ("min-height:50px", 20, 50.0),
        ("height:100%", 20, 22.0),
        ("width:48px", 20, 48.0),
        ("aspect-ratio:1/2;min-width:0", 20, 18.0),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=grid><div id=track><div class=row><div class=row><button id=button><span id=icon></span></button></div></div></div><div id=main></div><div id=end></div></div>",
            &format!(
                "*{{box-sizing:border-box}}body{{margin:0}}#grid{{display:grid;grid-template-columns:auto minmax(0,1fr) auto;column-gap:8px;width:640px;padding:8px}}#track{{min-width:0;justify-self:start}}.row{{display:flex;min-width:0;align-items:center}}#button{{display:flex;align-items:center;justify-content:center;height:36px;aspect-ratio:1;flex-shrink:0;border:1px solid transparent;padding:0;{extra}}}#icon{{display:block;width:{icon_width}px;height:20px;flex-shrink:0}}#end{{width:110px}}"
            ),
            700.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(
            rect("#track").size.width,
            expected,
            "{extra} icon={icon_width}"
        );
        assert_eq!(
            rect("#button").size.width,
            expected,
            "{extra} icon={icon_width}"
        );
        assert_eq!(rect("#main").size.width, 498.0 - expected, "{extra}");
    }
}

#[test]
fn line_height_math_resolves_in_actual_line_layout() {
    for (leading, expected) in [
        ("calc(var(--size) * var(--relaxed))", 26.0),
        ("calc(1.5 / 1)", 24.0),
        ("calc(125% + 3px)", 23.0),
        ("clamp(20px,calc(1em + 8px),28px)", 24.0),
        ("calc(1rem + 4px)", 20.0),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><p id=p>One line</p><div id=next>Next</div>",
            &format!(
                "html,body,p,div{{display:block;margin:0}}html,body{{font-size:16px}}p{{margin:0;--size:16px;--relaxed:1.625;line-height:{leading}}}"
            ),
            500.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert!(
            (rect("#p").size.height - expected).abs() < 0.01,
            "{leading}"
        );
        assert!(
            (rect("#next").origin.y - expected).abs() < 0.01,
            "{leading}"
        );
    }
}

#[test]
fn grid_auto_track_can_shrink_to_explicit_minimum_while_inner_flex_ellipsizes() {
    for (minimum, justify, expected) in [
        ("0", "normal", 320.0),
        ("0", "start", 320.0),
        ("500px", "normal", 500.0),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><body><div id='grid'><div id='item'><div id='row'><span id='label'>ABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZ</span><div id='icon'></div></div></div></div></body>",
            &format!(
                "html,body{{margin:0}} #grid{{width:320px;display:grid;grid-template-rows:1fr;overflow:hidden;justify-content:{justify}}} #item{{min-width:{minimum};min-height:0}} #row{{display:flex;min-width:0}} #label{{flex:1;min-width:0;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}} #icon{{width:20px;height:20px;flex-shrink:0}}"
            ),
            900.0,
        );
        let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
        assert_eq!(rect("#item").size.width, expected, "{minimum} {justify}");
        assert_eq!(rect("#row").size.width, expected);
        assert_eq!(rect("#label").size.width, expected - 20.0);
        assert_eq!(rect("#icon").origin.x, expected - 20.0);
    }
}

#[test]
fn grid_auto_minimum_reduction_preserves_unbreakable_default_and_fixed_tracks() {
    let html = "<!doctype html><body><div id='grid'><div id='fixed'></div><div id='item'>ABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZ</div></div></body>";
    for (minimum, shrink) in [("0", true), ("auto", false)] {
        let (output, _, layout) = pipeline(
            html,
            &format!(
                "html,body{{margin:0}} #grid{{display:grid;width:320px;grid-template-columns:100px auto}} #item{{min-width:{minimum};white-space:nowrap}}"
            ),
            900.0,
        );
        let fixed = fragment(&layout, find(&output.dom, "#fixed")).rect;
        let item = fragment(&layout, find(&output.dom, "#item")).rect;
        assert_eq!(fixed.size.width, 100.0);
        assert_eq!(item.origin.x, 100.0);
        if shrink {
            assert_eq!(item.size.width, 220.0);
        } else {
            assert!(item.size.width > 220.0, "{item:?}");
        }
    }
}

#[test]
fn grid_static_absolute_block_alignment_respects_content_box_and_explicit_insets() {
    let (output, _, layout) = pipeline(
        "<!doctype html><div id='grid'><div id='normal'></div><div id='center'></div><div id='end'></div><div id='selfend'></div><div id='inset'></div></div>",
        "html,body {margin:0} #grid {display:grid;position:relative;width:100px;height:100px;padding:10px;border:3px solid black;align-items:center} \
         #grid>div {position:absolute;width:50px;height:50px} \
         #normal {align-self:start} #end {align-self:end} #selfend {align-self:self-end} #inset {top:2px}",
        400.0,
    );
    for (selector, y) in [
        ("#normal", 13.0),
        ("#center", 38.0),
        ("#end", 63.0),
        ("#selfend", 63.0),
        ("#inset", 5.0),
    ] {
        let f = fragment(&layout, find(&output.dom, selector));
        assert_eq!(f.rect.origin.y, y, "{selector}");
    }
}

#[test]
fn cyclic_atomic_width_does_not_expand_a_max_content_grid_flex_item() {
    let (output, _, layout) = pipeline(
        "<header id='header'><div id='left'></div><div id='center'><div id='label'></div><div id='action'></div></div><div id='right'><div id='basis'></div><div id='overlay'><div id='empty'></div></div></div></header>",
        "* {box-sizing:border-box} html,body {margin:0} \
         header {display:flex;position:fixed;inset:0 0 auto;height:52px;align-items:center;overflow-x:clip} \
         #left,#right {position:relative;display:grid;grid-template-columns:max-content minmax(0,auto);flex:none;min-width:max-content;height:100%} \
         #left {width:340px} #center {display:flex;flex:1 1 0%;min-width:0;padding-inline:8px;align-items:center;height:100%} \
         #label {flex:1 1 0%;min-width:0} #action {flex:none;width:121px;height:36px} \
         #basis {grid-column:1;grid-row:1} #overlay {grid-column:1/-1;grid-row:1;height:100%;min-width:max-content;position:relative} \
         #empty {display:inline-flex;height:100%;width:100%;align-items:center}",
        1180.0,
    );
    for (selector, x, width) in [
        ("#header", 0.0, 1180.0),
        ("#left", 0.0, 340.0),
        ("#center", 340.0, 840.0),
        ("#label", 348.0, 703.0),
        ("#action", 1051.0, 121.0),
        ("#right", 1180.0, 0.0),
    ] {
        let f = fragment(&layout, find(&output.dom, selector));
        assert_eq!(
            (f.rect.origin.x, f.rect.size.width),
            (x, width),
            "{selector}"
        );
    }
}

#[test]
fn overflowing_flex_groups_preserve_positional_alignment_and_safe_distribution() {
    // Chrome reference: two fixed 80px items and a 10px gap in a 100px
    // container. Auto margins consume no negative space; explicit center/end
    // still determine alignment. Distributed alignment keeps the base gap.
    for (justify, row, reverse) in [
        ("flex-start", (0.0, 90.0), (20.0, -70.0)),
        ("flex-end", (-70.0, 20.0), (90.0, 0.0)),
        ("center", (-35.0, 55.0), (55.0, -35.0)),
        ("space-between", (0.0, 90.0), (20.0, -70.0)),
        ("space-around", (0.0, 90.0), (90.0, 0.0)),
        ("space-evenly", (0.0, 90.0), (90.0, 0.0)),
        ("start", (0.0, 90.0), (90.0, 0.0)),
        ("end", (-70.0, 20.0), (20.0, -70.0)),
    ] {
        for (direction, expected) in [("row", row), ("row-reverse", reverse)] {
            for margin in ["", "#a{margin-left:auto}"] {
                let (output, _, layout) = pipeline(
                    "<!doctype html><body><div id='flex'><div id='a'></div><div id='b'></div></div></body>",
                    &format!(
                        "html,body,div{{display:block;margin:0}} #flex{{display:flex;margin-left:100px;width:100px;height:30px;flex-direction:{direction};justify-content:{justify};gap:10px}} #flex>div{{width:80px;height:20px;flex:none}} {margin}"
                    ),
                    400.0,
                );
                let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
                let origin = rect("#flex").origin.x;
                assert_eq!(
                    (rect("#a").origin.x - origin, rect("#b").origin.x - origin),
                    expected,
                    "{justify} {direction} {margin}"
                );
            }
        }
    }
}

#[test]
fn grid_place_items_centres_intrinsic_width_and_height_inside_margin_box() {
    let (output, _, layout) = pipeline(
        "<!doctype html><div id=grid><div id=item><div id=child></div></div></div>",
        "html,body,div{display:block;margin:0}#grid{display:grid;width:200px;height:100px;place-items:center} #item{padding:5px;border:1px solid;margin-left:6px;margin-right:2px} #child{width:60px;height:20px}",
        300.,
    );
    let rect = |s| fragment(&layout, find(&output.dom, s)).rect;
    assert_eq!(rect("#item"), PhysicalRect::new(66., 34., 72., 32.));
    assert_eq!(rect("#child"), PhysicalRect::new(72., 40., 60., 20.));
}

#[test]
fn grid_place_items_variable_respects_later_longhands_and_rtl() {
    for (direction, alignment, expected) in [
        ("ltr", "start", 6.),
        ("rtl", "start", 126.),
        ("ltr", "right", 126.),
        ("rtl", "left", 6.),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=grid><div id=item><div id=child></div></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#grid{{display:grid;width:200px;height:100px;direction:{direction};--a:center;place-items:var(--a);justify-items:{alignment}}}#item{{padding:5px;border:1px solid;margin-left:6px;margin-right:2px}}#child{{width:60px;height:20px}}"
            ),
            300.,
        );
        assert_eq!(
            fragment(&layout, find(&output.dom, "#item")).rect,
            PhysicalRect::new(expected, 34., 72., 32.),
            "{direction} {alignment}"
        );
    }
}

#[test]
fn grid_auto_margin_absorbs_free_space_before_inline_self_alignment() {
    let (output, _, layout) = pipeline(
        "<!doctype html><div id=grid><div id=item></div></div>",
        "html,body,div{display:block;margin:0}#grid{display:grid;width:200px;height:100px;place-items:center}#item{width:50px;height:20px;margin-left:auto;margin-right:5px;justify-self:left}",
        300.,
    );
    assert_eq!(
        fragment(&layout, find(&output.dom, "#item")).rect,
        PhysicalRect::new(145., 40., 50., 20.)
    );
}

#[test]
fn grid_inline_alignment_safe_overflow_and_orthogonal_baseline_fallback() {
    for (align, writing, width, expected) in [
        ("safe center", "horizontal-tb", 160., 0.),
        ("unsafe center", "horizontal-tb", 160., -30.),
        ("baseline", "vertical-rl", 30., 70.),
        ("first baseline", "vertical-lr", 30., 0.),
        ("last baseline", "vertical-rl", 30., 0.),
        ("last baseline", "vertical-lr", 30., 70.),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=grid><div id=item></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#grid{{display:grid;width:100px;height:100px;grid-template-columns:100px;place-items:center {align}}}#item{{width:{width}px;height:20px;writing-mode:{writing}}}"
            ),
            300.,
        );
        let item = fragment(&layout, find(&output.dom, "#item")).rect;
        assert_eq!(
            item,
            PhysicalRect::new(expected, 40., width, 20.),
            "{align} {writing}"
        );
    }
}

#[test]
fn grid_legacy_justify_items_propagates_only_legacy_alignment() {
    for (outer, override_css, expect) in [
        ("legacy center", "", 35.),
        ("center legacy", "justify-items:legacy", 35.),
        ("legacy right", "justify-items:initial", 70.),
        ("right", "", 0.),
        ("legacy right", "justify-items:normal", 0.),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=outer><div id=middle><div id=grid><div id=item></div></div></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#outer{{justify-items:{outer}}}#middle{{{override_css}}} #grid{{display:grid;width:100px;height:100px;}}#item{{width:30px;height:20px}}"
            ),
            300.,
        );
        let grid = fragment(&layout, find(&output.dom, "#grid")).rect;
        let item = fragment(&layout, find(&output.dom, "#item")).rect;
        assert_eq!(
            item.origin.x - grid.origin.x,
            expect,
            "{outer} {override_css}"
        );
    }
}

#[test]
fn fixed_grid_intrinsic_width_ignores_cyclic_gutters_then_lays_them_out() {
    for (display, dimensions, gap, expected_box, expected_step) in [
        ("inline-grid", "", "20%", 80., 56.),
        (
            "inline-grid",
            "min-width:140px;min-height:140px",
            "20%",
            140.,
            68.,
        ),
        ("inline-grid", "", "calc(20px + 5%)", 100., 65.),
        ("grid", "width:80px", "20%", 80., 56.),
        ("grid", "width:80px;height:120px", "20%", 120., 64.),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=grid><div id=a></div><div id=b></div><div id=c></div><div id=d></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#grid{{display:{display};grid-template-columns:40px 40px;grid-template-rows:40px 40px;gap:{gap};{dimensions}}}"
            ),
            300.,
        );
        let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
        let grid = rect("#grid");
        assert_eq!(
            grid.size.height, expected_box,
            "{display} {dimensions} {gap}"
        );
        if display == "inline-grid" {
            assert_eq!(grid.size.width, expected_box, "{dimensions} {gap}");
            assert_eq!(rect("#b").origin.x - rect("#a").origin.x, expected_step);
        }
        assert_eq!(rect("#c").origin.y - rect("#a").origin.y, expected_step);
        assert_eq!((rect("#a").size.width, rect("#a").size.height), (40., 40.));
    }
}

#[test]
fn fixed_grid_cyclic_gaps_preserve_auto_height_with_spanning_item() {
    let (output, _, layout) = pipeline(
        "<!doctype html><div id=grid><div id=span></div></div>",
        "html,body,div{display:block;margin:0}#grid{display:inline-grid;width:50px;grid-template-columns:50px;grid-template-rows:40px 60px;row-gap:10%}#span{grid-row:1 / 3}",
        300.,
    );
    let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
    assert_eq!(
        (rect("#grid").size.width, rect("#grid").size.height),
        (50., 100.)
    );
    assert_eq!(
        (rect("#span").size.width, rect("#span").size.height),
        (50., 110.)
    );
}

#[test]
fn auto_grid_intrinsic_tracks_and_cyclic_gutters_match_used_geometry() {
    let (output, _, layout) = pipeline(
        "<!doctype html><div id=grid><div id=a></div><div id=b></div><div id=c></div><div id=d></div><span id=absolute></span></div>",
        "html,body,div{display:block;margin:0}#grid{display:grid;float:left;grid:auto auto / auto auto;position:relative;gap:15% 10%;padding:5px;border:5px solid teal}#grid>div{width:70px;height:30px;margin:5px 10px;border:5px solid aqua}#absolute{position:absolute;width:300px;height:200px}",
        800.,
    );
    let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
    let grid = rect("#grid");
    assert_eq!((grid.size.width, grid.size.height), (220., 120.));
    for (id, x, y) in [
        ("#a", 20., 15.),
        ("#b", 140., 15.),
        ("#c", 20., 80.),
        ("#d", 140., 80.),
    ] {
        let item = rect(id);
        assert_eq!(
            (
                item.origin.x - grid.origin.x,
                item.origin.y - grid.origin.y,
                item.size.width,
                item.size.height
            ),
            (x, y, 80., 40.)
        );
    }
}

#[test]
fn grid_template_shorthand_sizes_inline_auto_and_mixed_columns() {
    for (columns, sizes, expected) in [
        ("auto auto", [40., 60., 100., 20.], (170., 110.)),
        ("40px auto", [50., 60., 20., 30.], (110., 50.)),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=grid><div id=a></div><div id=b></div><div id=c></div><div id=d></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#grid{{display:inline-grid;--tracks:auto auto / {columns};grid-template:var(--tracks);gap:10px}}#grid>div{{height:20px}}#a{{width:{}px}}#b{{width:{}px}}#c{{width:{}px}}#d{{width:{}px}}",
                sizes[0], sizes[1], sizes[2], sizes[3]
            ),
            800.,
        );
        let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
        let grid = rect("#grid");
        assert_eq!((grid.size.width, grid.size.height), (expected.0, 50.));
        assert_eq!(rect("#b").origin.x - grid.origin.x, expected.1, "{columns}");
        assert_eq!(rect("#c").origin.y - grid.origin.y, 30.);
    }
}

#[test]
fn cyclic_auto_row_gaps_resolve_after_used_min_max_height_and_stretch() {
    for (height_limit, expected_height, y) in [
        ("min-height:140px", 140., 84.),
        ("max-height:60px", 60., 52.),
        ("", 80., 56.),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=grid><div id=a></div><div id=b></div><div id=c></div><div id=d></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#grid{{display:grid;width:100px;grid-template:auto auto / 50px 50px;gap:20% 0;{height_limit}}}#grid>div{{height:40px}}"
            ),
            300.,
        );
        let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
        let grid = rect("#grid");
        assert_eq!(grid.size.height, expected_height, "{height_limit}");
        assert_eq!(rect("#c").origin.y - grid.origin.y, y, "{height_limit}");
        assert_eq!(rect("#c").size.height, 40.);
    }
}

#[test]
fn grid_auto_flow_shorthand_cycles_implicit_rows_and_columns_and_resets_subproperties() {
    for (grid_css, width, height, expected) in [
        (
            "grid:auto-flow 30px 50px / 50px 50px;gap:10px 0",
            100.,
            130.,
            [
                (0., 0., 50., 30.),
                (50., 0., 50., 30.),
                (0., 40., 50., 50.),
                (50., 40., 50., 50.),
                (0., 100., 50., 30.),
                (50., 100., 50., 30.),
            ],
        ),
        (
            "grid:20px 40px / auto-flow 30px 50px;gap:0 10px",
            150.,
            60.,
            [
                (0., 0., 30., 20.),
                (0., 20., 30., 40.),
                (40., 0., 50., 20.),
                (40., 20., 50., 40.),
                (100., 0., 30., 20.),
                (100., 20., 30., 40.),
            ],
        ),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=grid><div id=a></div><div id=b></div><div id=c></div><div id=d></div><div id=e></div><div id=f></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#grid{{display:grid;width:{width}px;grid-auto-rows:90px;grid-auto-columns:80px;grid-auto-flow:column dense;{grid_css}}}"
            ),
            300.,
        );
        let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
        let grid = rect("#grid");
        assert_eq!(
            (grid.size.width, grid.size.height),
            (width, height),
            "{grid_css}"
        );
        for (id, (x, y, w, h)) in ["#a", "#b", "#c", "#d", "#e", "#f"]
            .into_iter()
            .zip(expected)
        {
            let item = rect(id);
            assert_eq!(
                (
                    item.origin.x - grid.origin.x,
                    item.origin.y - grid.origin.y,
                    item.size.width,
                    item.size.height
                ),
                (x, y, w, h),
                "{grid_css} {id}"
            );
        }
    }
}

#[test]
fn intrinsic_max_content_track_preserves_narrow_column_inside_flex_grid() {
    for width in [340_f32, 50.] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=outer><div id=grid><div id=a><div id=icon></div></div><div id=b><div id=text></div></div></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#outer{{display:flex;width:{width}px;height:52px}}#grid{{display:grid;width:100%;height:100%;grid-template-columns:max-content minmax(0,auto);min-width:max-content;flex-shrink:0}}#icon{{width:8px;height:20px}}#text{{width:100px;height:18px}}"
            ),
            800.,
        );
        let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
        // min-width:max-content overrides the smaller flex width: 8 + 100.
        let used = width.max(108.);
        assert_eq!(rect("#grid"), PhysicalRect::new(0., 0., used, 52.));
        assert_eq!(rect("#a"), PhysicalRect::new(0., 0., 8., 52.));
        assert_eq!(rect("#b"), PhysicalRect::new(8., 0., used - 8., 52.));
    }
}

#[test]
fn intrinsic_grid_track_keywords_match_min_max_content_and_fixed_minimum_growth() {
    for (track, grid_width, item_width) in [
        ("min-content", 120., 40.),
        ("max-content", 120., 70.),
        ("max-content", 40., 70.),
        ("minmax(0,auto)", 40., 40.),
        ("minmax(0,auto)", 120., 120.),
        ("minmax(0,min-content)", 120., 40.),
        ("minmax(0,max-content)", 120., 70.),
        ("minmax(0,max-content)", 40., 40.),
        ("minmax(30px,max-content)", 20., 30.),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=grid><div id=item><span id=a></span><wbr><span id=b></span></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#grid{{display:grid;width:{grid_width}px;grid-template-columns:{track}}}span{{display:inline-block;height:10px}}#a{{width:30px}}#b{{width:40px}}"
            ),
            300.,
        );
        let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
        assert_eq!(rect("#grid").size.width, grid_width, "{track}");
        assert_eq!(rect("#item").size.width, item_width, "{track} {grid_width}");
    }
}

#[test]
fn intrinsic_grid_tracks_contribute_to_shrink_to_fit_width() {
    for (track, expected) in [
        ("min-content", 40.),
        ("max-content", 70.),
        ("minmax(0,auto)", 40.),
        ("minmax(0,min-content)", 40.),
        ("minmax(0,max-content)", 40.),
    ] {
        let (output, _, layout) = pipeline(
            "<!doctype html><div id=outer><div id=grid><div id=item><span id=a></span><wbr><span id=b></span></div></div></div>",
            &format!(
                "html,body,div{{display:block;margin:0}}#outer{{width:40px}}#grid{{display:inline-grid;grid-template-columns:{track}}}span{{display:inline-block;height:10px}}#a{{width:30px}}#b{{width:40px}}"
            ),
            300.,
        );
        let rect = |id| fragment(&layout, find(&output.dom, id)).rect;
        assert_eq!(rect("#grid").size.width, expected, "{track}");
        assert_eq!(rect("#item").size.width, expected, "{track}");
    }
}

#[test]
fn nested_float_navigation_shrink_to_fit_counts_each_adjacent_outer_box() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='outer'><div id='quick'></div><div id='accounts'></div><ul id='links'><li id='a'><a><i></i></a></li><li id='b'><a><i></i></a></li><li id='c'><a><i></i></a></li><li id='d'><a><i></i></a></li></ul></div></body>",
        "html,body,div,ul,li,a,i {display:block;margin:0;padding:0} #outer{float:right;margin-right:40px} #quick{float:right;width:69px;height:43px} #accounts{float:right;width:175px;height:42px} #links{float:right} li,a{float:left} li{height:43px} a{padding:10px 14px} i{height:23px} #a i{width:25px} #b i,#c i{width:43px} #d i{width:73px}",
        1180.0,
    );
    for (selector, x, w) in [
        ("#outer", 600., 540.),
        ("#quick", 1071., 69.),
        ("#accounts", 896., 175.),
        ("#links", 600., 296.),
        ("#a", 600., 53.),
        ("#b", 653., 71.),
        ("#c", 724., 71.),
        ("#d", 795., 101.),
    ] {
        let f = layout
            .fragments
            .iter()
            .find(|f| f.source == Some(find(&output.dom, selector)))
            .expect("fragment");
        assert_eq!(
            (f.rect.origin.x, f.rect.origin.y, f.rect.size.width),
            (x, 0., w),
            "{selector}"
        );
    }
}

#[test]
fn fit_content_flex_button_uses_children_and_padding_not_stretch() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='parent'><div><button id='button'><span id='label'></span></button></div></div></body>",
        "html,body,div{display:block;margin:0} #parent{display:flex;flex-direction:column;width:254px;margin-left:13px} #button{display:flex;width:fit-content;box-sizing:border-box;max-width:calc(100% - 38px);min-width:0;height:36px;align-items:center;justify-content:center;padding:0 10px;border:0} #label{display:block;width:36px;height:26px;flex-shrink:0}",
        1180.0,
    );
    for (selector, x, w, h) in [("#button", 13., 56., 36.), ("#label", 23., 36., 26.)] {
        let f = layout
            .fragments
            .iter()
            .find(|f| f.source == Some(find(&output.dom, selector)))
            .expect("fragment");
        assert_eq!(
            (f.rect.origin.x, f.rect.size.width, f.rect.size.height),
            (x, w, h),
            "{selector}"
        );
    }
}

#[test]
fn nested_normal_blocks_keep_their_box_while_lines_wrap_around_external_floats() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id=root><div id=left></div><div id=right></div><div id=normal><div id=nested><span id=a class=marker></span><span id=b class=marker></span><span id=c class=marker></span></div></div><div id=bfc></div><div id=clear></div></div></body>",
        "html,body,div,p{display:block;margin:0;padding:0} #root{width:240px;overflow:hidden} #left{float:left;width:60px;height:40px} #right{float:right;width:50px;height:30px} #normal{height:20px;background:red} #nested{font:10px/20px sans-serif} .marker{display:inline-block;width:60px;height:20px;vertical-align:top;background:green} #bfc{overflow:hidden;height:10px;background:blue} #clear{clear:both;height:10px}",
        240.0,
    );
    let rect = |selector| fragment(&layout, find(&output.dom, selector)).rect;
    // Independently verified with Chrome 159. Ordinary boxes have the
    // containing width and only line boxes shorten; the BFC itself avoids
    // the floats. A subsequent clear resumes the full width.
    for (selector, expected) in [
        ("#root", PhysicalRect::new(0.0, 0.0, 240.0, 50.0)),
        ("#normal", PhysicalRect::new(0.0, 0.0, 240.0, 20.0)),
        ("#nested", PhysicalRect::new(0.0, 0.0, 240.0, 40.0)),
        ("#a", PhysicalRect::new(60.0, 0.0, 60.0, 20.0)),
        ("#b", PhysicalRect::new(120.0, 0.0, 60.0, 20.0)),
        ("#c", PhysicalRect::new(60.0, 20.0, 60.0, 20.0)),
        ("#bfc", PhysicalRect::new(60.0, 20.0, 130.0, 10.0)),
        ("#clear", PhysicalRect::new(0.0, 40.0, 240.0, 10.0)),
    ] {
        assert_eq!(rect(selector), expected, "{selector}");
    }
}

#[test]
fn nowrap_inline_atomic_sequence_keeps_intrinsic_width_and_outer_wrap_context() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div class='viewport'><span id='strip'><span id='a' class='chip'></span><span id='b' class='chip'></span><span id='c' class='chip'></span></span></div><div class='viewport' id='normal'><span id='wrap'><span id='d' class='chip'></span><span id='e' class='chip'></span> <span id='f' class='chip'></span></span></div><div class='viewport'><span id='forced'><span class='chip'></span><br><span id='after' class='chip'></span></span></div></body>",
        "html,body,div {display:block;margin:0} .viewport{width:320px;height:56px;overflow:hidden;white-space:nowrap} #strip,#wrap,#forced{display:inline-block;height:56px} .chip{display:inline-flex;width:140px;height:32px;margin:12px 12px 12px 0;white-space:normal} #normal,#wrap{white-space:normal}",
        800.0,
    );
    for (selector, x, y, w) in [
        ("#strip", 0., 0., 456.),
        ("#a", 0., 12., 140.),
        ("#b", 152., 12., 140.),
        ("#c", 304., 12., 140.),
        ("#wrap", 0., 56., 320.),
        ("#d", 0., 68., 140.),
        ("#e", 152., 68., 140.),
        ("#f", 0., 124., 140.),
        ("#forced", 0., 112., 152.),
        ("#after", 0., 180., 140.),
    ] {
        let f = layout
            .fragments
            .iter()
            .find(|f| f.source == Some(find(&output.dom, selector)))
            .expect("fragment");
        assert_eq!(
            (f.rect.origin.x, f.rect.origin.y, f.rect.size.width),
            (x, y, w),
            "{selector}"
        );
    }
}

#[test]
fn max_content_inline_wrap_is_invariant_under_horizontal_translation() {
    let cases = [0.0, 0.1, 10.3, 100.2, 1000.1, 10_000.2, 100_000.1];
    for size in [9.73, 11.2, 12.3, 13.17] {
        for offset in cases {
            let (parsed, _, layout) = pipeline(
                "<!doctype html><div id='a'>123 A</div>",
                &format!(
                    "html,body,div{{display:block;margin:0}} #a{{margin-left:{offset}px;width:max-content;font-size:{size}px;line-height:21px}}"
                ),
                200_000.0,
            );
            let rect = fragment(&layout, find(&parsed.dom, "#a")).rect;
            assert_eq!(
                rect.size.height, 21.0,
                "size={size} offset={offset} rect={rect:?}"
            );
            // A real one-hundredth CSS pixel less room still wraps; this is
            // not an arbitrary visual threshold or a blanket nowrap rule.
            let width = rect.size.width - 0.01;
            let (parsed, _, layout) = pipeline(
                "<!doctype html><div id='a'>123 A</div>",
                &format!(
                    "html,body,div{{display:block;margin:0}} #a{{margin-left:{offset}px;width:{width}px;font-size:{size}px;line-height:21px}}"
                ),
                200_000.0,
            );
            let narrower = fragment(&layout, find(&parsed.dom, "#a")).rect;
            assert_eq!(
                narrower.size.height, 42.0,
                "size={size} offset={offset} narrower={narrower:?}"
            );
        }
    }
}

#[test]
fn reference_line_box_preserves_used_height_and_baseline_exactly() {
    use crate::solver::{TextMeasure, TextMeasurer};

    // The nominal face supplies 0.8em ascent and 0.2em descent. At 36px,
    // the former independent f32 sums produced 54.000004 rather than 54.
    for (font_size, height) in [(12.0_f32, 18.0_f32), (24.0, 36.0), (36.0, 54.0)] {
        let metrics = TextMeasure {
            advance: 0.0,
            ascent: font_size * 0.8,
            descent: font_size * 0.2,
        };
        let expected_baseline =
            (height - (metrics.ascent + metrics.descent)) / 2.0 + metrics.ascent;
        let (ascent, descent) = SimpleTextMeasurer.line_box_metrics(height, metrics);
        assert_eq!(ascent.to_bits(), expected_baseline.to_bits());
        assert_eq!((ascent + descent).to_bits(), height.to_bits());
    }
}
