//! Regression tests for CSS Overflow 3 §3.1: what layout resolves for a box
//! that clips its overflow, and the difference between a clip and a scrollport.

#![allow(clippy::float_cmp)]

use render_dom::NodeId;

use crate::geometry::PhysicalPoint;
use crate::scrollport::{ClipMode, ScrollportGeometry};
use crate::solver::LayoutOutput;
use crate::solver::tests::{find, fragment, pipeline_with_options};

// These pre-existing mode/range/sticky tests intentionally describe overlay
// geometry (no reserved track). Keep those same assertions portable instead
// of reading a host-dependent classic policy. Classic occupancy is exercised
// independently below against measured browser geometry.
fn pipeline(
    html: &str,
    css: &str,
    width: f32,
) -> (
    render_html::ParseOutput,
    std::collections::BTreeMap<render_dom::NodeId, render_css::computed::ComputedStyle>,
    LayoutOutput,
) {
    pipeline_with_options(
        html,
        css,
        crate::LayoutOptions {
            viewport: crate::PhysicalSize {
                width,
                height: 600.0,
            },
            scrollbar_metrics: crate::ScrollbarMetrics {
                normal: 0.0,
                thin: 0.0,
            },
            ..crate::LayoutOptions::default()
        },
    )
}

const RESET: &str = "html, body, div { display: block; margin: 0; padding: 0 }";

fn near(actual: f32, expected: f32) -> bool {
    (actual - expected).abs() < 0.01
}

fn scrollport(layout: &LayoutOutput, source: NodeId) -> ScrollportGeometry {
    *layout
        .fragments
        .scrollport(fragment(layout, source).id)
        .unwrap_or_else(|| panic!("the element does not clip its overflow"))
}

#[test]
fn a_fixed_height_box_that_overflows_reports_a_scrollable_range() {
    // §3.1: `overflow: auto` makes the padding box a scrollport. The clip is the
    // padding box in document space, and the range is what the content reaches
    // past it.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='feed'>\
           <div id='a'>one</div><div id='b'>two</div><div id='c'>three</div></div></body>",
        &format!(
            "{RESET} #feed {{ width: 200px; height: 100px; overflow: auto }}\
             #a, #b, #c {{ height: 40px }}"
        ),
        400.0,
    );
    let dom = &output.dom;
    let feed = scrollport(&layout, find(dom, "#feed"));
    assert_eq!(feed.mode, ClipMode::Scrollport);
    assert!(near(feed.clip.origin.y, 0.0), "{feed:?}");
    assert!(near(feed.clip.size.width, 200.0), "{feed:?}");
    assert!(near(feed.clip.size.height, 100.0), "{feed:?}");
    // Three 40px rows in a 100px box reach 120, so the vertical range is 20.
    assert!(near(feed.scrollable.height, 120.0), "{feed:?}");
    assert_eq!(feed.max_scroll_offset(), PhysicalPoint { x: 0.0, y: 20.0 });
    assert_eq!(
        feed.clamp_scroll_offset(PhysicalPoint { x: 5.0, y: 500.0 }),
        PhysicalPoint { x: 0.0, y: 20.0 }
    );
}

#[test]
fn empty_overwide_block_border_edge_is_not_erased_by_its_used_end_margin() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='scroller'><div id='child'></div></div></body>",
        &format!(
            "{RESET} #scroller {{ box-sizing:border-box; width:200px; height:80px; border:2px solid black; overflow:auto }} #child {{ width:350px; height:160px }}"
        ),
        800.0,
    );
    let dom = &output.dom;
    let child = fragment(&layout, find(dom, "#child"));
    let crate::fragment::FragmentKind::Box(geometry) = &child.kind else {
        panic!("child box")
    };
    assert!(near(geometry.border_rect().size.width, 350.0));
    assert!(
        geometry.margin_rect().right() < geometry.border_rect().right(),
        "the normal block's used negative end margin must be represented"
    );
    let scroller = scrollport(&layout, find(dom, "#scroller"));
    assert!(near(scroller.clip.size.width, 196.0), "{scroller:?}");
    // CSS Overflow 3 §3.3 includes border boxes independently of margin
    // areas. This empty box contributes even without a line/text fragment.
    assert!(near(scroller.scrollable.width, 350.0), "{scroller:?}");
    assert!(near(scroller.scrollable.height, 160.0), "{scroller:?}");
    assert_eq!(
        scroller.max_scroll_offset(),
        PhysicalPoint { x: 154.0, y: 84.0 }
    );
}

#[test]
fn negative_block_end_margin_cannot_shrink_reachable_border_overflow() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='scroller'><div id='child'></div></div></body>",
        &format!(
            "{RESET} #scroller {{ width:200px; height:80px; overflow:auto }} #child {{ width:40px; height:160px; margin-bottom:-100px }}"
        ),
        800.0,
    );
    let scroller = scrollport(&layout, find(&output.dom, "#scroller"));
    assert!(near(scroller.scrollable.height, 160.0), "{scroller:?}");
    assert_eq!(
        scroller.max_scroll_offset(),
        PhysicalPoint { x: 0.0, y: 80.0 }
    );
}

#[test]
fn inner_overwide_border_does_not_escape_its_scrollport_into_outer_extent() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='outer'><div id='inner'><div id='child'></div></div></div></body>",
        &format!(
            "{RESET} #outer {{ width:200px; height:100px; overflow:auto }} #inner {{ width:100px; height:50px; overflow:auto }} #child {{ width:350px; height:20px }}"
        ),
        800.0,
    );
    let dom = &output.dom;
    let inner = scrollport(&layout, find(dom, "#inner"));
    let outer = scrollport(&layout, find(dom, "#outer"));
    assert!(near(inner.scrollable.width, 350.0), "{inner:?}");
    assert!(near(outer.scrollable.width, 200.0), "{outer:?}");
    assert_eq!(outer.max_scroll_offset(), PhysicalPoint::default());
}

#[test]
fn a_clip_is_not_a_scrollport() {
    // §3.1: `hidden` and `auto` look the same to layout - both clip - and
    // differ in whether there is anything to scroll. A clip has no range at all,
    // so it is a different mode rather than a scrollport with a zero offset.
    let (output, _, layout) = pipeline(
        "<!doctype html><body>\
           <div id='clipped'><div id='a'>one</div><div id='b'>two</div></div>\
           <div id='scrolled'><div id='c'>three</div><div id='d'>four</div></div></body>",
        &format!(
            "{RESET} #clipped, #scrolled {{ width: 200px; height: 100px }}\
             #clipped {{ overflow: hidden }} #scrolled {{ overflow: scroll }}\
             #clipped div, #scrolled div {{ height: 60px }}"
        ),
        400.0,
    );
    let dom = &output.dom;
    let clipped = scrollport(&layout, find(dom, "#clipped"));
    let scrolled = scrollport(&layout, find(dom, "#scrolled"));
    assert_eq!(clipped.mode, ClipMode::Clip);
    assert_eq!(scrolled.mode, ClipMode::Scrollport);
    // The same geometry, so nothing about the clip rectangle distinguishes them.
    assert_eq!(clipped.clip.size, scrolled.clip.size);
    // Both report the same content extent, and only one of them can be scrolled:
    // a clip's overflow is measured but unreachable, which is the whole
    // difference between the two modes.
    assert_eq!(clipped.scrollable, scrolled.scrollable);
    assert!(near(scrolled.scrollable.height, 120.0), "{scrolled:?}");
    assert_eq!(clipped.max_scroll_offset(), PhysicalPoint::default());
    assert_eq!(
        scrolled.max_scroll_offset(),
        PhysicalPoint { x: 0.0, y: 20.0 }
    );
    assert_eq!(
        clipped.clamp_scroll_offset(PhysicalPoint { x: 0.0, y: 20.0 }),
        PhysicalPoint::default()
    );
    assert_eq!(
        scrolled.clamp_scroll_offset(PhysicalPoint { x: 0.0, y: 20.0 }),
        PhysicalPoint { x: 0.0, y: 20.0 }
    );
}

#[test]
fn a_visible_overflow_clips_nothing_and_is_not_recorded() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='open'><div id='a'>one</div></div></body>",
        &format!("{RESET} #open {{ width: 200px; height: 20px; overflow: visible }}"),
        400.0,
    );
    let dom = &output.dom;
    let open = fragment(&layout, find(dom, "#open"));
    assert!(layout.fragments.scrollport(open.id).is_none());
    assert_eq!(layout.fragments.scrollports().count(), 0);
}

#[test]
fn a_nested_scrollport_does_not_enlarge_the_one_around_it() {
    // The inner box clips its own content, so that content is not reachable
    // through the outer box either: the outer's range stops at the inner box.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='outer'>\
           <div id='inner'><div id='a'>one</div><div id='b'>two</div>\
             <div id='c'>three</div></div></div></body>",
        &format!(
            "{RESET} #outer {{ width: 300px; height: 60px; overflow: auto }}\
             #inner {{ width: 200px; height: 50px; overflow: auto }}\
             #a, #b, #c {{ height: 40px }}"
        ),
        400.0,
    );
    let dom = &output.dom;
    let outer = scrollport(&layout, find(dom, "#outer"));
    let inner = scrollport(&layout, find(dom, "#inner"));
    assert!(near(inner.scrollable.height, 120.0), "{inner:?}");
    // The inner box is 50 tall and does not itself overflow the outer box, so
    // the outer range is its own height: the inner content is not counted.
    assert!(near(outer.scrollable.height, 60.0), "{outer:?}");
    assert_eq!(outer.max_scroll_offset(), PhysicalPoint::default());
}

#[test]
fn the_scrollport_rectangle_is_the_padding_box_not_the_border_box() {
    // §3.1: the scrollport is the padding box, so the border and padding of the
    // scrolling box are inside the clip and do not move it.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='feed'><div id='a'>one</div>\
           <div id='b'>two</div></div></body>",
        &format!(
            "{RESET} #feed {{ width: 200px; height: 40px; overflow: auto;\
               border: 5px solid black; padding: 7px }} #a, #b {{ height: 40px }}"
        ),
        400.0,
    );
    let dom = &output.dom;
    let box_rect = fragment(&layout, find(dom, "#feed")).rect;
    let feed = scrollport(&layout, find(dom, "#feed"));
    // The clip starts inside the border and stops before the content.
    assert!(
        near(feed.clip.origin.x, box_rect.origin.x + 5.0),
        "{feed:?}"
    );
    assert!(
        near(feed.clip.origin.y, box_rect.origin.y + 5.0),
        "{feed:?}"
    );
    // The padding box is the border box without the border: the padding is
    // inside the scrollport, not outside it.
    assert!(
        near(feed.clip.size.width, box_rect.size.width - 10.0),
        "{feed:?} {box_rect:?}"
    );
    assert!(near(feed.clip.size.height, 54.0), "{feed:?} {box_rect:?}");
    // The content is laid out inside the padding box, so what it reaches is
    // measured from the clip's own origin and includes the padding below it.
    // Independent Chrome reports 94px: 7px start padding + 80px children
    // + 7px end padding. The previous 87px calculation omitted the trailing
    // padding; occupancy (classic/overlay) doesn't change this extent.
    assert!(near(feed.scrollable.height, 94.0), "{feed:?}");
}

#[test]
fn overflow_on_one_axis_only_scrolls_that_axis() {
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='feed'>\
           <div id='wide'>a wide row</div></div></body>",
        &format!(
            "{RESET} #feed {{ width: 100px; height: 100px; overflow-x: auto;\
               overflow-y: hidden }} #wide {{ width: 300px; height: 40px }}"
        ),
        400.0,
    );
    let dom = &output.dom;
    let feed = scrollport(&layout, find(dom, "#feed"));
    assert_eq!(feed.mode, ClipMode::Scrollport);
    assert!(
        near(feed.scrollable.width, 300.0),
        "the row is wider than the clip: {feed:?}"
    );
    assert!(
        near(feed.scrollable.height, feed.clip.size.height),
        "the vertical axis does not scroll: {feed:?}"
    );
    assert_eq!(
        feed.max_scroll_offset(),
        PhysicalPoint { x: 200.0, y: 0.0 },
        "{feed:?}: one axis scrolls, so the box is a scrollport, but not on y"
    );
}

#[test]
fn a_scrollport_reports_the_contract_a_shell_needs_to_drive_it() {
    // What the shell needs for each box: the rectangle to clip to, and the
    // range to clamp a wheel or a drag against. `hidden` gets a rectangle and no
    // range; `auto` gets both.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='hidden'><div id='a'>one</div>\
           <div id='b'>two</div></div>\
           <div id='auto'><div id='c'>three</div><div id='d'>four</div></div></body>",
        &format!(
            "{RESET} #hidden, #auto {{ width: 200px; height: 100px }}\
             #hidden {{ overflow: hidden }} #auto {{ overflow: auto }}\
             #hidden div, #auto div {{ height: 60px }}"
        ),
        400.0,
    );
    let dom = &output.dom;
    let entries: Vec<_> = layout.fragments.scrollports().collect();
    assert_eq!(entries.len(), 2, "both boxes clip, and nothing else does");
    let (hidden_id, hidden) = entries[0];
    let (_, auto) = entries[1];
    assert_eq!(hidden.mode, ClipMode::Clip);
    assert_eq!(auto.mode, ClipMode::Scrollport);
    assert_eq!(hidden_id, fragment(&layout, find(dom, "#hidden")).id);
    assert_eq!(auto.max_scroll_offset().y, 20.0, "two 60px rows: {auto:?}");
    assert_eq!(hidden.max_scroll_offset().y, 0.0);
}

#[test]
fn a_text_overflow_clip_is_still_a_clip() {
    // `text-overflow: ellipsis` needs a clipping overflow to mean anything
    // (§3.1), and it must not be mistaken for a scrollport.
    let (output, _, layout) = pipeline(
        "<!doctype html><body><div id='line'>a long line of text</div></body>",
        &format!(
            "{RESET} #line {{ width: 60px; overflow: hidden; text-overflow: ellipsis;\
               white-space: nowrap }}"
        ),
        400.0,
    );
    let dom = &output.dom;
    let line = scrollport(&layout, find(dom, "#line"));
    assert_eq!(line.mode, ClipMode::Clip);
    assert_eq!(line.max_scroll_offset(), PhysicalPoint::default());
}

#[test]
fn root_scroll_extent_stops_at_nested_overflow_clip() {
    for (overflow, expected) in [
        ("auto", 600.0),
        ("hidden", 600.0),
        ("clip", 600.0),
        ("visible", 1820.0),
    ] {
        let (_, _, layout) = pipeline(
            "<!doctype html><div id='outer'><div id='tall'></div></div><div id='marker'></div>",
            &format!(
                "{RESET} #outer {{width:200px;height:140px;overflow:{overflow}}} #tall {{width:160px;height:1820px}} #marker {{height:20px}}"
            ),
            800.0,
        );
        assert_eq!(
            layout.fragments.scrollable_content_size.height, expected,
            "{overflow}"
        );
        assert_eq!(
            layout.fragments.max_scroll_offset().y,
            expected - 600.0,
            "{overflow}"
        );
    }
}

#[test]
fn root_scroll_extent_distinguishes_axes_of_overflow_clip() {
    for (axes, (width, height)) in [
        ("overflow-x:clip;overflow-y:visible", (800.0, 1820.0)),
        ("overflow-x:visible;overflow-y:clip", (1500.0, 600.0)),
        ("overflow-x:hidden;overflow-y:visible", (800.0, 600.0)),
    ] {
        let (_, _, layout) = pipeline(
            "<!doctype html><div id='outer'><div id='tall'></div></div>",
            &format!(
                "{RESET} #outer {{width:200px;height:140px;{axes}}} #tall {{width:1500px;height:1820px}}"
            ),
            800.0,
        );
        assert_eq!(
            layout.fragments.scrollable_content_size.width, width,
            "{axes}"
        );
        assert_eq!(
            layout.fragments.scrollable_content_size.height, height,
            "{axes}"
        );
    }
}

#[test]
fn root_scroll_extent_distinguishes_positioned_containing_blocks() {
    for (outer, child, height) in [
        ("", "position:absolute", 1820.0),
        ("position:relative;", "position:absolute", 600.0),
        ("", "position:fixed", 600.0),
        ("transform:translateX(0px);", "position:fixed", 600.0),
        (
            "overflow:visible;transform:translateX(0px);",
            "position:fixed",
            1820.0,
        ),
    ] {
        let (_, _, layout) = pipeline(
            "<!doctype html><div id='outer'><div id='tall'><div id='inner'></div></div></div>",
            &format!(
                "{RESET} #outer {{width:200px;height:140px;overflow:hidden;{outer}}} #tall {{{child};top:0;left:0;width:160px;height:1820px}} #inner {{height:1820px}}"
            ),
            800.0,
        );
        assert_eq!(
            layout.fragments.scrollable_content_size.height, height,
            "{outer}{child}"
        );
    }
}

#[test]
fn root_scroll_extent_ignores_overflow_propagated_to_viewport() {
    for style in [
        "html {overflow:auto}",
        "html {overflow:hidden}",
        "body {overflow:auto}",
    ] {
        let (_, _, layout) = pipeline(
            "<!doctype html><div id='tall'></div>",
            &format!("{RESET} {style} #tall {{height:1820px}}"),
            800.0,
        );
        assert_eq!(
            layout.fragments.scrollable_content_size.height, 1820.0,
            "{style}"
        );
    }
}

#[test]
fn nested_scroll_ranges_are_independent_for_cssom_and_wheel_axes() {
    for (overflow, programmatic, wheel) in [
        ("auto", (100.0, 100.0), (100.0, 100.0)),
        ("hidden", (100.0, 100.0), (0.0, 0.0)),
        ("clip", (0.0, 0.0), (0.0, 0.0)),
        ("hidden auto", (100.0, 100.0), (0.0, 100.0)),
        ("clip auto", (100.0, 100.0), (0.0, 100.0)),
        ("visible hidden", (100.0, 100.0), (100.0, 0.0)),
        ("clip visible", (0.0, 0.0), (0.0, 0.0)),
    ] {
        let (out, _, layout) = pipeline(
            "<!doctype html><body><div id=s><div id=c></div></div></body>",
            &format!(
                "{RESET} #s{{width:100px;height:100px;overflow:{overflow}}} #c{{width:200px;height:200px}}"
            ),
            400.0,
        );
        let port = scrollport(&layout, find(&out.dom, "#s"));
        let p = port.max_programmatic_offset();
        let w = port.max_scroll_offset();
        assert_eq!((p.x, p.y), programmatic, "{overflow}");
        assert_eq!((w.x, w.y), wheel, "{overflow}");
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one measured table asserts gutter/client/outer geometry across all policy combinations"
)]
fn stable_classic_gutter_reduces_client_area_without_changing_outer_box() {
    use crate::{
        FormattingLimits, LayoutOptions, PhysicalSize, ScrollbarMetrics, SimpleTextMeasurer,
        build_formatting_tree, layout_formatting_tree,
    };
    // Independently measured in Chromium on a 400 CSS px viewport: the
    // 200px content-box + 5px padding/3px border is always 216px outside;
    // thin both-edges reserves 10 CSS px on each inline edge.
    for (
        gutter,
        direction,
        width,
        overflow,
        box_sizing,
        expected_outer,
        expected_child_x,
        expected_child_width,
        expected_client_width,
    ) in [
        (
            "stable both-edges",
            "ltr",
            "thin",
            "auto",
            "content-box",
            216.0,
            18.0,
            180.0,
            190.0,
        ),
        (
            "both-edges stable",
            "ltr",
            "thin",
            "hidden",
            "border-box",
            200.0,
            18.0,
            164.0,
            174.0,
        ),
        (
            "stable",
            "rtl",
            "thin",
            "auto",
            "content-box",
            216.0,
            18.0,
            190.0,
            200.0,
        ),
        (
            "stable",
            "ltr",
            "thin",
            "auto",
            "content-box",
            216.0,
            8.0,
            190.0,
            200.0,
        ),
        (
            "stable both-edges",
            "ltr",
            "none",
            "auto",
            "content-box",
            216.0,
            8.0,
            200.0,
            210.0,
        ),
        (
            "stable both-edges",
            "ltr",
            "thin",
            "visible",
            "content-box",
            216.0,
            8.0,
            200.0,
            210.0,
        ),
        (
            "stable both-edges",
            "ltr",
            "thin",
            "clip",
            "content-box",
            216.0,
            8.0,
            200.0,
            210.0,
        ),
        (
            "stable both-edges",
            "ltr",
            "auto",
            "auto",
            "content-box",
            216.0,
            23.0,
            170.0,
            180.0,
        ),
    ] {
        let css = format!(
            "{RESET} #box{{width:200px;height:80px;padding:5px;border:3px solid black;scrollbar-gutter:{gutter};scrollbar-width:{width};overflow:{overflow};direction:{direction};box-sizing:{box_sizing}}} #child{{height:20px}} "
        );
        let (parsed, styles, _) = pipeline(
            "<!doctype html><body><div id=box><div id=child></div></div></body>",
            &css,
            400.0,
        );
        let formatting = build_formatting_tree(&parsed.dom, &styles, &FormattingLimits::default());
        for (metrics, classic) in [
            (
                ScrollbarMetrics {
                    normal: 15.0,
                    thin: 10.0,
                },
                true,
            ),
            (
                ScrollbarMetrics {
                    normal: 0.0,
                    thin: 0.0,
                },
                false,
            ),
        ] {
            let layout = layout_formatting_tree(
                &parsed.dom,
                &formatting,
                &styles,
                LayoutOptions {
                    viewport: PhysicalSize {
                        width: 400.0,
                        height: 300.0,
                    },
                    scrollbar_metrics: metrics,
                    ..LayoutOptions::default()
                },
                &SimpleTextMeasurer,
            );
            let box_fragment = fragment(&layout, find(&parsed.dom, "#box"));
            let child = fragment(&layout, find(&parsed.dom, "#child"));
            let crate::fragment::FragmentKind::Box(box_geo) = &box_fragment.kind else {
                panic!("expected box")
            };
            let gutter_used = layout
                .fragments
                .scrollport(box_fragment.id)
                .map_or_else(Default::default, |port| port.gutter);
            let client = box_geo.client_rect(gutter_used);
            let label = (gutter, direction, width, overflow, box_sizing, classic);
            assert!(
                near(box_fragment.rect.size.width, expected_outer),
                "{label:?} {box_fragment:?}"
            );
            assert!(
                near(
                    child.rect.origin.x - box_fragment.rect.origin.x,
                    if classic { expected_child_x } else { 8.0 }
                ),
                "{label:?} {child:?}"
            );
            assert!(
                near(
                    child.rect.size.width,
                    if classic {
                        expected_child_width
                    } else {
                        expected_outer - 16.0
                    }
                ),
                "{label:?} {child:?}"
            );
            assert!(
                near(
                    client.size.width,
                    if classic {
                        expected_client_width
                    } else {
                        expected_outer - 6.0
                    }
                ),
                "{label:?} {client:?}"
            );
        }
    }
}

#[test]
fn classic_forced_and_solved_auto_scrollbars_occupy_both_real_axes() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    let html = "<!doctype html><body><div id=box><div id=child></div></div></body>";
    // Actual Chrome headless independent oracle (200px width, 5px padding,
    // 3px border, thin 10px bars): geometry is unrelated to painting a thumb.
    for (height, x, y, child_w, child_h, outer_h, client_w, client_h, scroll_w, scroll_h) in [
        (
            "80px", "auto", "auto", 100, 20, 96.0, 210.0, 90.0, 210.0, 90.0,
        ),
        (
            "80px", "auto", "auto", 300, 20, 96.0, 210.0, 80.0, 310.0, 80.0,
        ),
        (
            "80px", "auto", "auto", 100, 160, 96.0, 200.0, 90.0, 200.0, 170.0,
        ),
        (
            "80px", "auto", "auto", 300, 160, 96.0, 200.0, 80.0, 310.0, 170.0,
        ),
        (
            "80px", "scroll", "scroll", 100, 20, 96.0, 200.0, 80.0, 200.0, 80.0,
        ),
        (
            "80px", "auto", "hidden", 300, 160, 96.0, 210.0, 80.0, 310.0, 170.0,
        ),
        (
            "80px", "hidden", "auto", 300, 160, 96.0, 200.0, 90.0, 310.0, 170.0,
        ),
        (
            "auto", "scroll", "auto", 300, 20, 46.0, 210.0, 30.0, 310.0, 30.0,
        ),
        (
            "5px", "scroll", "scroll", 100, 20, 21.0, 200.0, 5.0, 200.0, 30.0,
        ),
        (
            "80px", "auto", "auto", 200, 160, 96.0, 200.0, 80.0, 210.0, 170.0,
        ),
    ] {
        let css = format!(
            "{RESET} #box {{width:200px;height:{height};padding:5px;border:3px solid black;overflow-x:{x};overflow-y:{y};scrollbar-width:thin}} #child{{width:{child_w}px;height:{child_h}px}}"
        );
        let (parsed, _, layout) = pipeline_with_options(
            html,
            &css,
            LayoutOptions {
                viewport: PhysicalSize {
                    width: 400.0,
                    height: 300.0,
                },
                scrollbar_metrics: ScrollbarMetrics {
                    normal: 15.0,
                    thin: 10.0,
                },
                ..LayoutOptions::default()
            },
        );
        let node = find(&parsed.dom, "#box");
        let rect = fragment(&layout, node).rect;
        let port = scrollport(&layout, node);
        let label = (height, x, y, child_w, child_h);
        assert!(
            near(rect.size.width, 216.0) && near(rect.size.height, outer_h),
            "{label:?} {rect:?}"
        );
        assert!(
            near(port.clip.size.width, client_w) && near(port.clip.size.height, client_h),
            "{label:?} {port:?}"
        );
        assert!(
            near(port.scrollable.width, scroll_w) && near(port.scrollable.height, scroll_h),
            "{label:?} {port:?}"
        );
        assert!(
            layout
                .diagnostics
                .iter()
                .all(|d| d.code != crate::LayoutDiagnosticCode::ScrollbarFeedbackLimit),
            "{label:?}"
        );
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "table keeps measured root, body and positioned descendant geometry together"
)]
fn explicit_root_gutter_shortens_initial_containing_block_not_root_padding() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    let html = "<!doctype html><body><div id=child></div><div id=absolute></div><div id=fixed></div></body>";
    // Independent Chrome standards-mode oracle at 800x600. The browser
    // viewport's scrollbar is overlay/hidden while classic stable space
    // remains reserved; clientWidth is the raw viewport.
    for (root, body, html_x, html_w, fixed_x, abs_x, scroll_w) in [
        ("", "", 10.0, 780.0, 780.0, 0.0, 800.0),
        (
            "scrollbar-gutter:stable",
            "",
            10.0,
            765.0,
            765.0,
            0.0,
            785.0,
        ),
        (
            "scrollbar-gutter:stable both-edges",
            "",
            25.0,
            750.0,
            765.0,
            15.0,
            770.0,
        ),
        (
            "direction:rtl;scrollbar-gutter:stable",
            "",
            10.0,
            765.0,
            765.0,
            0.0,
            785.0,
        ),
        (
            "scrollbar-gutter:stable;scrollbar-width:thin",
            "",
            10.0,
            770.0,
            770.0,
            0.0,
            790.0,
        ),
        (
            "scrollbar-gutter:stable;scrollbar-width:none",
            "",
            10.0,
            780.0,
            780.0,
            0.0,
            800.0,
        ),
        (
            "",
            "overflow:auto;scrollbar-gutter:stable",
            10.0,
            780.0,
            780.0,
            0.0,
            800.0,
        ),
        (
            "scrollbar-gutter:stable;overflow:clip",
            "",
            10.0,
            765.0,
            765.0,
            0.0,
            785.0,
        ),
    ] {
        let css = format!(
            "{RESET} html{{margin:10px;padding:10px;border:5px solid black;{root}}} body{{height:100px;margin:10px;{body}}} #child{{width:100%;height:10px}} #absolute{{position:absolute;left:0;top:0;width:20px;height:20px}} #fixed{{position:fixed;right:0;top:0;width:20px;height:20px}}"
        );
        let (parsed, _, layout) = pipeline_with_options(
            html,
            &css,
            LayoutOptions {
                viewport: PhysicalSize {
                    width: 800.0,
                    height: 600.0,
                },
                scrollbar_metrics: ScrollbarMetrics {
                    normal: 15.0,
                    thin: 10.0,
                },
                ..LayoutOptions::default()
            },
        );
        let rect = fragment(&layout, find(&parsed.dom, "html")).rect;
        assert!(
            near(rect.origin.x, html_x) && near(rect.size.width, html_w),
            "{root} {body} {rect:?}"
        );
        assert!(
            near(
                fragment(&layout, find(&parsed.dom, "#fixed")).rect.origin.x,
                fixed_x
            ),
            "{root} {body}"
        );
        assert!(
            near(
                fragment(&layout, find(&parsed.dom, "#absolute"))
                    .rect
                    .origin
                    .x,
                abs_x
            ),
            "{root} {body}"
        );
        assert!(
            near(layout.fragments.scrollable_content_size.width, scroll_w),
            "{root} {body} {:?}",
            layout.fragments.scrollable_content_size
        );
        assert_eq!(layout.fragments.viewport.width, 800.0);
        assert_eq!(layout.fragments.max_scroll_offset().x, 0.0);
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "the measured table covers each independent overflow and block-margin combination"
)]
fn trailing_scrollport_padding_follows_only_static_flow_margin_area() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    // Independent Chrome classical scrollbars, not the hidden scrollbar
    // screenshot mode. Visual nested/positioned overflow remains reachable,
    // but the parent padding is not appended again to every border box.
    for (css, nested, client_w, client_h, scroll_w, scroll_h) in [
        (
            "#c{height:100px;margin-bottom:-10px}",
            false,
            100.,
            100.,
            100.,
            100.,
        ),
        (
            "#c{height:100px;margin-bottom:0}",
            false,
            85.,
            100.,
            85.,
            110.,
        ),
        (
            "#c{height:100px;margin-bottom:10px}",
            false,
            85.,
            100.,
            85.,
            120.,
        ),
        (
            "#c{height:130px;margin-bottom:-30px}",
            false,
            85.,
            100.,
            85.,
            130.,
        ),
        (
            "#c{height:80px}#d{height:100px}",
            true,
            100.,
            100.,
            100.,
            100.,
        ),
        (
            "#c{height:80px;margin-bottom:10px}#d{height:100px;margin-bottom:-20px}",
            true,
            100.,
            100.,
            100.,
            100.,
        ),
        (
            "#c{height:100px;width:100px;position:absolute;left:0;top:0}",
            false,
            100.,
            100.,
            100.,
            100.,
        ),
        (
            "#c{height:100px;width:100px;position:relative;left:5px}",
            false,
            85.,
            85.,
            110.,
            110.,
        ),
        (
            "#c{height:20px;width:100px;margin-right:-10px}",
            false,
            100.,
            100.,
            100.,
            100.,
        ),
        ("#c{height:20px;width:100px}", false, 100., 85., 110., 85.),
        (
            "#c{height:20px;width:80px}#d{height:20px;width:110px}",
            true,
            100.,
            85.,
            110.,
            85.,
        ),
    ] {
        let markup = if nested {
            "<!doctype html><body><div id=p><div id=c><div id=d></div></div></div></body>"
        } else {
            "<!doctype html><body><div id=p><div id=c></div></div></body>"
        };
        let (parsed, _, layout) = pipeline_with_options(
            markup,
            &format!(
                "{RESET} #p{{position:relative;width:100px;height:100px;box-sizing:border-box;overflow:auto;padding-right:10px;padding-bottom:10px}} {css}"
            ),
            LayoutOptions {
                viewport: PhysicalSize {
                    width: 800.,
                    height: 600.,
                },
                scrollbar_metrics: ScrollbarMetrics {
                    normal: 15.,
                    thin: 10.,
                },
                ..LayoutOptions::default()
            },
        );
        let port = scrollport(&layout, find(&parsed.dom, "#p"));
        assert!(
            near(port.clip.size.width, client_w) && near(port.clip.size.height, client_h),
            "{css} {port:?}"
        );
        assert!(
            near(port.scrollable.width, scroll_w) && near(port.scrollable.height, scroll_h),
            "{css} {port:?}"
        );
    }
}

#[test]
fn forced_classic_scrollbars_keep_physical_axes_in_orthogonal_writing_mode() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    // Chrome uses the same physical overflow-x/y tracks in all writing modes
    // for these empty inline-blocks. This does not assert full orthogonal flow.
    for mode in ["horizontal-tb", "vertical-rl", "vertical-lr"] {
        for (axis, height, client_w) in [("x", 17., 100.), ("y", 2., 85.)] {
            let (parsed, _, layout) = pipeline_with_options(
                "<!doctype html><body><div id=p></div></body>",
                &format!(
                    "{RESET} #p{{display:inline-block;width:100px;border:1px solid black;writing-mode:{mode};overflow-{axis}:scroll}}"
                ),
                LayoutOptions {
                    viewport: PhysicalSize {
                        width: 800.,
                        height: 600.,
                    },
                    scrollbar_metrics: ScrollbarMetrics {
                        normal: 15.,
                        thin: 10.,
                    },
                    ..LayoutOptions::default()
                },
            );
            let node = find(&parsed.dom, "#p");
            assert!(
                near(fragment(&layout, node).rect.size.height, height),
                "{mode} {axis}"
            );
            let port = scrollport(&layout, node);
            assert!(
                near(port.clip.size.width, client_w) && near(port.clip.size.height, 0.),
                "{mode} {axis} {port:?}"
            );
        }
    }
}

#[test]
fn overflow_clip_margin_limits_descendant_overflow_forwarding_and_not_client_box() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    for (margin, extent, client) in [(0., 100., 100.), (10., 110., 85.), (100., 150., 85.)] {
        let (parsed, _, layout) = pipeline_with_options(
            "<!doctype html><body><div id=p><div id=clip><div id=child></div></div></div></body>",
            &format!(
                "{RESET} #p{{width:100px;height:100px;overflow:auto}} #clip{{width:100px;height:100px;overflow:clip;overflow-clip-margin:{margin}px}} #child{{width:200px;height:200px;position:relative;left:-50px;top:-50px}}"
            ),
            LayoutOptions {
                viewport: PhysicalSize {
                    width: 800.,
                    height: 600.,
                },
                scrollbar_metrics: ScrollbarMetrics {
                    normal: 15.,
                    thin: 10.,
                },
                ..LayoutOptions::default()
            },
        );
        let outer = scrollport(&layout, find(&parsed.dom, "#p"));
        let inner = scrollport(&layout, find(&parsed.dom, "#clip"));
        assert!(
            near(outer.clip.size.width, client) && near(outer.clip.size.height, client),
            "{margin} {outer:?}"
        );
        assert!(
            near(outer.scrollable.width, extent) && near(outer.scrollable.height, extent),
            "{margin} {outer:?}"
        );
        assert!(near(inner.clip.size.width, 100.) && near(inner.clip.size.height, 100.));
        assert!(near(inner.paint_clip_rect().size.width, 100. + 2. * margin));
        assert_eq!(inner.max_programmatic_offset(), PhysicalPoint::default());
    }
}

#[test]
fn scrollable_clip_margin_can_shrink_but_border_box_cannot_expand_track_clip() {
    for (value, expected) in [
        ("content-box", 100.),
        ("padding-box -10px", 100.),
        ("padding-box 20px", 120.),
        ("border-box -1000px", 120.),
    ] {
        let (parsed, _, layout) = pipeline(
            "<!doctype html><body><div id=clip><div id=child></div></div></body>",
            &format!(
                "{RESET} #clip{{width:100px;height:100px;padding:10px;border:5px solid black;overflow:hidden;overflow-clip-margin:{value}}} #child{{width:200px;height:200px}}"
            ),
            800.,
        );
        let port = scrollport(&layout, find(&parsed.dom, "#clip"));
        assert!(
            near(port.clip.size.width, 120.) && near(port.paint_clip_rect().size.width, expected),
            "{value} {port:?}"
        );
    }
}

#[test]
fn collapsed_last_child_margin_does_not_invent_an_auto_scrollbar() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    // Real Chrome CSS overflow-negative-margin-dynamic geometry: the
    // auto-height parent's +10px and last child's -20px collapse to -10px.
    let (parsed, _, layout) = pipeline_with_options(
        "<!doctype html><body><div id=p><div id=c><div id=d></div></div><div id=target></div></div></body>",
        &format!(
            "{RESET} #p{{position:relative;width:100px;height:100px;box-sizing:border-box;overflow:auto;padding-bottom:10px}} #c{{margin-bottom:10px}} #d{{height:100px;margin-bottom:-20px}} #target{{position:absolute;top:10px;left:0}}"
        ),
        LayoutOptions {
            viewport: PhysicalSize {
                width: 800.,
                height: 600.,
            },
            scrollbar_metrics: ScrollbarMetrics {
                normal: 15.,
                thin: 10.,
            },
            ..LayoutOptions::default()
        },
    );
    let p = scrollport(&layout, find(&parsed.dom, "#p"));
    assert!(
        near(p.clip.size.width, 100.) && near(p.clip.size.height, 100.),
        "{p:?}"
    );
    assert!(
        near(p.scrollable.width, 100.) && near(p.scrollable.height, 100.),
        "{p:?}"
    );
}

#[test]
fn empty_auto_scrollport_does_not_grow_due_to_positioned_overflow() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    // Chrome classical scrollbar oracle: an overflow:auto box with a
    // zero-height flow child remains 0px tall, unlike overflow:scroll.
    for (mode, flow_height, expected_height) in
        [("auto", 0., 0.), ("auto", 1., 16.), ("scroll", 0., 15.)]
    {
        let (parsed, _, layout) = pipeline_with_options(
            "<!doctype html><body><div id=p><div id=c><div id=d></div></div></div></body>",
            &format!(
                "{RESET} #p{{width:300px;overflow:{mode}}} #c{{height:{flow_height}px;position:relative}} #d{{position:absolute;top:0;left:0;width:300px;height:300px}}"
            ),
            LayoutOptions {
                viewport: PhysicalSize {
                    width: 800.,
                    height: 600.,
                },
                scrollbar_metrics: ScrollbarMetrics {
                    normal: 15.,
                    thin: 10.,
                },
                ..LayoutOptions::default()
            },
        );
        let p = scrollport(&layout, find(&parsed.dom, "#p"));
        assert!(
            near(p.clip.size.width, 285.) && near(p.clip.size.height, flow_height),
            "{p:?}"
        );
        assert!(
            near(p.clip.size.height + p.gutter.bottom, expected_height),
            "{p:?}"
        );
        assert!(
            near(p.scrollable.width, 300.) && near(p.scrollable.height, 300.),
            "{p:?}"
        );
    }
}

#[test]
fn paint_containment_clips_overflow_from_ancestor_but_retains_own_extent() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    for declaration in ["contain:paint", "content-visibility:auto"] {
        let (parsed, _, layout) = pipeline_with_options(
            "<!doctype html><body><div id=p><div id=c><div id=d></div></div></div></body>",
            &format!(
                "{RESET} #p{{width:200px;height:150px;overflow:auto}} #c{{width:100px;height:100px;{declaration}}} #d{{width:400px;height:90px}}"
            ),
            LayoutOptions {
                viewport: PhysicalSize {
                    width: 800.,
                    height: 600.,
                },
                scrollbar_metrics: ScrollbarMetrics {
                    normal: 15.,
                    thin: 10.,
                },
                ..LayoutOptions::default()
            },
        );
        let p = scrollport(&layout, find(&parsed.dom, "#p"));
        let c = scrollport(&layout, find(&parsed.dom, "#c"));
        assert!(
            near(p.clip.size.width, 200.) && near(p.clip.size.height, 150.),
            "{p:?}"
        );
        assert!(
            near(p.scrollable.width, 200.) && near(p.scrollable.height, 150.),
            "{p:?}"
        );
        assert!(
            c.clips_content && near(c.clip.size.width, 100.) && near(c.scrollable.width, 400.),
            "{c:?}"
        );
        assert_eq!(c.max_scroll_offset(), PhysicalPoint::default());
        assert_eq!(c.max_programmatic_offset(), PhysicalPoint::default());
    }
}

#[test]
fn classic_gutters_contribute_to_intrinsic_flex_width_not_definite_width() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    for (overflow, gutter, inline_gutter) in [
        ("hidden", "auto", 0.),
        ("hidden", "stable", 10.),
        ("hidden", "stable both-edges", 20.),
        ("auto", "auto", 0.),
        ("auto", "stable", 10.),
        ("auto", "stable both-edges", 20.),
        ("scroll", "auto", 10.),
        ("scroll", "stable", 10.),
        ("scroll", "stable both-edges", 20.),
        ("visible", "stable", 0.),
        ("clip", "stable", 0.),
    ] {
        for width in ["auto", "max-content", "min-content", "200px"] {
            let (parsed, _, layout) = pipeline_with_options(
                "<!doctype html><body><div id=parent><div id=p><div id=child></div></div></div></body>",
                &format!(
                    "{RESET} #parent{{display:flex;width:400px;height:80px}} #p{{flex:0 1 auto;width:{width};height:60px;padding:5px;border:3px solid black;overflow:{overflow};scrollbar-width:thin;scrollbar-gutter:{gutter}}} #child{{width:100px;height:20px}}"
                ),
                LayoutOptions {
                    viewport: PhysicalSize {
                        width: 400.,
                        height: 300.,
                    },
                    scrollbar_metrics: ScrollbarMetrics {
                        normal: 15.,
                        thin: 10.,
                    },
                    ..LayoutOptions::default()
                },
            );
            let node = find(&parsed.dom, "#p");
            let expected = if width == "200px" {
                216.
            } else {
                116. + inline_gutter
            };
            let actual = fragment(&layout, node).rect.size.width;
            assert!(
                near(actual, expected),
                "{overflow} {gutter} {width} got {actual} expected {expected}"
            );
        }
    }
}

#[test]
fn classic_intrinsic_gutter_preserves_width_across_formatting_contexts() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    // All 300 combinations independently measured by Chrome159 on the same
    // 100x20 child, 5px padding, 3px border, and thin 10px classic tracks.
    for (parent, placement) in [
        ("display:block", "display:inline-block"),
        ("display:flex", "flex:0 1 auto"),
        ("display:block", "float:left"),
        ("display:block", "position:absolute"),
        (
            "display:block",
            "display:inline-grid;grid-template-columns:100px",
        ),
    ] {
        for width in ["auto", "max-content", "min-content", "200px"] {
            for overflow in ["hidden", "auto", "scroll", "visible", "clip"] {
                for gutter in ["auto", "stable", "stable both-edges"] {
                    let (parsed, _, layout) = pipeline_with_options(
                        "<!doctype html><body><div id=parent><div id=p><div id=child></div></div></div></body>",
                        &format!(
                            "{RESET} #parent{{{parent};width:400px;height:80px}} #p{{{placement};width:{width};height:60px;padding:5px;border:3px solid black;overflow:{overflow};scrollbar-width:thin;scrollbar-gutter:{gutter}}} #child{{width:100px;height:20px}}"
                        ),
                        LayoutOptions {
                            viewport: PhysicalSize {
                                width: 400.,
                                height: 300.,
                            },
                            scrollbar_metrics: ScrollbarMetrics {
                                normal: 15.,
                                thin: 10.,
                            },
                            ..LayoutOptions::default()
                        },
                    );
                    let node = find(&parsed.dom, "#p");
                    let stable =
                        gutter != "auto" && matches!(overflow, "hidden" | "auto" | "scroll");
                    let gutter_width = if stable && gutter == "stable both-edges" {
                        20.
                    } else if stable || overflow == "scroll" {
                        10.
                    } else {
                        0.
                    };
                    let expected = if width == "200px" {
                        216.
                    } else {
                        116. + gutter_width
                    };
                    let actual = fragment(&layout, node).rect.size.width;
                    assert!(
                        near(actual, expected),
                        "{parent} {placement} {overflow} {gutter} {width} got {actual} expected {expected}"
                    );
                }
            }
        }
    }
}

#[test]
fn classic_intrinsic_gutter_survives_size_containment() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    for display in ["inline-block", "inline-flex", "inline-grid"] {
        for fallback in [0, 40] {
            for width in ["auto", "max-content", "min-content", "80px"] {
                for gutter in ["auto", "stable both-edges"] {
                    let (parsed, _, layout) = pipeline_with_options(
                        "<!doctype html><body><div id=p><span id=child>FAIL</span></div></body>",
                        &format!(
                            "{RESET} #p{{display:{display};contain:size;contain-intrinsic-size:{fallback}px;width:{width};border:5px solid black;overflow:scroll;scrollbar-gutter:{gutter}}}"
                        ),
                        LayoutOptions {
                            viewport: PhysicalSize {
                                width: 400.,
                                height: 300.,
                            },
                            scrollbar_metrics: ScrollbarMetrics {
                                normal: 15.,
                                thin: 10.,
                            },
                            ..LayoutOptions::default()
                        },
                    );
                    let expected = if width == "80px" {
                        90.
                    } else {
                        10. + f32::from(u16::try_from(fallback).unwrap())
                            + if gutter == "auto" { 15. } else { 30. }
                    };
                    let actual = fragment(&layout, find(&parsed.dom, "#p")).rect.size.width;
                    assert!(
                        near(actual, expected),
                        "{display} {width} {fallback} {gutter}: got {actual} expected {expected}"
                    );
                }
            }
        }
    }
}

#[test]
fn observed_auto_vertical_scrollbar_contributes_to_intrinsic_ancestors() {
    use crate::{LayoutOptions, PhysicalSize, ScrollbarMetrics};
    // Independent Chromium Linux geometry: no contribution for a fitting
    // auto child, 15px for a genuinely overflowing auto or forced scroll
    // child, and no enlargement of explicit 70px widths.
    for (placement, parent, nested) in [
        ("display:inline-block", "", false),
        ("float:left", "", false),
        ("position:absolute", "", false),
        ("position:absolute", "", true),
        ("flex:0 0 auto", "display:flex;align-items:start", false),
        ("display:inline-grid", "", false),
    ] {
        for child_height in [20, 79, 80] {
            for overflow in ["auto", "scroll", "hidden"] {
                for width in ["auto", "max-content", "min-content", "70px"] {
                    let (html, rules) = if nested {
                        (
                            "<!doctype html><body><div id=parent><div id=p><div id=scroll><div id=child></div></div></div></div></body>",
                            format!(
                                "#p{{{placement};width:{width}}} #scroll{{overflow-x:auto;overflow-y:{overflow};height:79px}}"
                            ),
                        )
                    } else {
                        (
                            "<!doctype html><body><div id=parent><div id=p><div id=child></div></div></body>",
                            format!(
                                "#p{{{placement};width:{width};overflow-x:auto;overflow-y:{overflow};height:79px}}"
                            ),
                        )
                    };
                    let (parsed, _, layout) = pipeline_with_options(
                        html,
                        &format!(
                            "{RESET} #parent{{position:relative;width:400px;height:100px;{parent}}} {rules} #child{{width:10px;height:{child_height}px}}"
                        ),
                        LayoutOptions {
                            viewport: PhysicalSize {
                                width: 400.,
                                height: 320.,
                            },
                            scrollbar_metrics: ScrollbarMetrics {
                                normal: 15.,
                                thin: 10.,
                            },
                            ..LayoutOptions::default()
                        },
                    );
                    let expected = if width == "70px" {
                        70.
                    } else if overflow == "scroll" || (overflow == "auto" && child_height > 79) {
                        25.
                    } else {
                        10.
                    };
                    let actual = fragment(&layout, find(&parsed.dom, "#p")).rect.size.width;
                    assert!(
                        near(actual, expected),
                        "{placement} nested={nested} {overflow} child={child_height} width={width}: {actual} != {expected}"
                    );
                }
            }
        }
    }
}

#[test]
fn hanging_preserved_spaces_do_not_extend_horizontal_scrollable_overflow() {
    for (mode, expected_overflow) in [("pre-wrap", false), ("pre", true), ("break-spaces", true)] {
        let (doc, _, layout) = pipeline(
            "<div id=d>ABCDE <span>FGH</span></div>",
            &format!(
                "{RESET} #d{{width:48px;height:100px;font:16px/20px monospace;white-space:{mode};overflow:auto}}"
            ),
            400.0,
        );
        let p = scrollport(&layout, find(&doc.dom, "#d"));
        assert_eq!(
            p.scrollable.width > p.clip.size.width + 0.01,
            expected_overflow,
            "{mode}: {p:?}"
        );
    }
}
