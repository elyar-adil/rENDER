//! Site-neutral Chrome 156 geometry oracle. The same authored HTML is
//! exercised by the headless/native differential check.
use super::tests::{find, pipeline};
use crate::PhysicalRect;

#[test]
fn fixed_descendants_follow_only_the_appropriate_alignment_axis() {
    let fixture = include_str!("fixed_axis_fixture.html");
    let (prefix, rest) = fixture.split_once("<style>").unwrap();
    let (css, markup) = rest.split_once("</style>").unwrap();
    let (document, _, layout) = pipeline(&format!("{prefix}{markup}"), css, 900.0);
    // Chromium 156.0.8078.159, viewport 900x600, no network resources.
    // Includes ordinary flex/grid/relative layout, both-auto and one-auto
    // viewport fixed insets, right inset, wrap cross-axis alignment,
    // nested fixed descendants, and transform-containing blocks.
    let expected = [
        ("#main", [200.0, 40.0, 600.0, 80.0]),
        ("#nav", [0.0, 0.0, 900.0, 30.0]),
        ("#abs", [200.0, 45.0, 100.0, 20.0]),
        ("#autox", [200.0, 80.0, 100.0, 20.0]),
        ("#autoy", [12.0, 40.0, 100.0, 20.0]),
        ("#bothauto", [200.0, 40.0, 100.0, 20.0]),
        ("#rtlright", [830.0, 45.0, 60.0, 20.0]),
        ("#outer", [200.0, 120.0, 120.0, 55.0]),
        ("#inner", [9.0, 11.0, 100.0, 20.0]),
        ("#inner-autox", [200.0, 125.0, 100.0, 20.0]),
        ("#inner-autoy", [33.0, 120.0, 100.0, 20.0]),
        ("#localouter", [200.0, 220.0, 120.0, 40.0]),
        ("#localinner", [205.0, 226.0, 50.0, 10.0]),
        ("#relative-child", [215.0, 60.0, 100.0, 20.0]),
        ("#relative-fixed", [7.0, 8.0, 100.0, 20.0]),
        ("#relative-static", [215.0, 60.0, 100.0, 20.0]),
        ("#trans", [200.0, 200.0, 600.0, 80.0]),
        ("#localfixed", [200.0, 200.0, 600.0, 30.0]),
        ("#grid", [0.0, 320.0, 800.0, 100.0]),
        ("#gridmain", [200.0, 320.0, 600.0, 100.0]),
        ("#gridfixed", [0.0, 305.0, 900.0, 30.0]),
        ("#gridautox", [200.0, 310.0, 100.0, 20.0]),
        ("#wrap", [0.0, 420.0, 300.0, 100.0]),
        ("#wrapitem", [0.0, 470.0, 200.0, 50.0]),
        ("#wrapfixed", [0.0, 7.0, 100.0, 20.0]),
        ("#wrapauto", [20.0, 470.0, 100.0, 20.0]),
    ];
    for (selector, [x, y, width, height]) in expected {
        let node = find(&document.dom, selector);
        let actual = layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(node))
            .unwrap_or_else(|| panic!("no fragment for {selector}"))
            .rect;
        assert_eq!(actual, PhysicalRect::new(x, y, width, height), "{selector}");
    }
}

#[test]
fn fixed_metadata_survives_grid_and_column_flex_final_fragment_remapping() {
    let fixture = include_str!("fixed_remap_fixture.html");
    let (prefix, rest) = fixture.split_once("<style>").unwrap();
    let (css, markup) = rest.split_once("</style>").unwrap();
    let (document, _, layout) = pipeline(&format!("{prefix}{markup}"), css, 900.0);
    // Chromium 156, 900x600. Grid's natural 10px cells stretch to the
    // sibling's 90px row; column flex's 10px items grow to 50px. Each
    // relayout reuses old fragment slots before the outer flex translation.
    // Both viewport-fixed and transform-contained fixed descendants must
    // keep the final-pass containing ids, including their used height.
    let expected = [
        ("#gm", [200.0, 20.0, 600.0, 140.0]),
        ("#grid", [200.0, 20.0, 300.0, 90.0]),
        ("#gp", [200.0, 20.0, 100.0, 90.0]),
        ("#gv", [2.0, 3.0, 30.0, 12.0]),
        ("#gax", [200.0, 44.0, 30.0, 12.0]),
        ("#gay", [12.0, 30.0, 30.0, 12.0]),
        ("#gt", [300.0, 20.0, 100.0, 90.0]),
        ("#gl", [304.0, 26.0, 90.0, 76.0]),
        ("#gla", [300.0, 35.0, 30.0, 12.0]),
        ("#growheight", [400.0, 20.0, 100.0, 90.0]),
        ("#fm", [200.0, 195.0, 600.0, 150.0]),
        ("#col", [200.0, 195.0, 300.0, 150.0]),
        ("#ft", [200.0, 195.0, 300.0, 50.0]),
        ("#fl", [205.0, 203.0, 290.0, 34.0]),
        ("#fla", [200.0, 209.0, 30.0, 12.0]),
        ("#fp", [200.0, 245.0, 300.0, 50.0]),
        ("#fv", [7.0, 9.0, 30.0, 12.0]),
        ("#fax", [200.0, 120.0, 30.0, 12.0]),
        ("#fay", [18.0, 255.0, 30.0, 12.0]),
        ("#filler", [200.0, 295.0, 300.0, 50.0]),
    ];
    for (selector, [x, y, width, height]) in expected {
        let node = find(&document.dom, selector);
        // Measuring-pass flex descendants intentionally retain arena slots;
        // actual DOM geometry must use only the final reachable tree.
        let actual = layout
            .fragments
            .reachable_fragments()
            .find(|fragment| fragment.source == Some(node))
            .unwrap_or_else(|| panic!("no fragment for {selector}"))
            .rect;
        assert_eq!(actual, PhysicalRect::new(x, y, width, height), "{selector}");
    }
}
