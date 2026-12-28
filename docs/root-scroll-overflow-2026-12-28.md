# Root scrollable overflow and CSSOM View

This change fixes a root-viewport correctness defect, not element-local scrolling or a JavaScript performance benchmark.

The old root extent took the union of every allocated arena fragment, before the solver attached overflow geometry. An inner `overflow: auto`, `hidden`, or `clip` box therefore exposed its unreachable descendants as extra document scrolling space. The new solver walk excludes abandoned fragments, stops each physical axis at an applicable clip, follows positioned containing blocks, excludes viewport-fixed subtrees, and ignores overflow propagated to the viewport itself. Root `documentElement` client/scroll dimensions now come from the viewport and that same used root extent. Explicit `window.scrollTo`/`scrollBy` requests use current layout metrics for clamping; the headless host publishes the actual accepted origin if a later layout shrinks the scrolling area.

Measured independent standards-mode controls on Chromium 158.0.8127.0 (neutral offline fixtures, no network sites):

- 15 root extent controls across nested overflow modes, asymmetric clip axes, absolute/fixed containing blocks, and viewport propagation.
- One 400 × 300 fixture changes a nested box from `auto` to `visible`, `hidden`, then `clip` in one script turn. Chromium reports `300,300,0,140|300,1820,1520,-1380|300,300,0,140|300,300,0,140` for document client height, scroll height, window scroll Y, and an outside marker's viewport Y.
- When a previously scrolled visible-overflow box is changed to hidden with no new scroll request, the next committed layout's later script turn reads `1000|0,300,140` (earlier scroll Y, current Y, root scroll height, marker Y).

The rENDER regressions exercise the real headless executable at DPR 1, 1.5, and 2, with both clipped and visible positive controls and delivered pixel checks, as well as the native browser application's wheel and hit routing with those scales. The latter is an application-level test, not a physical desktop pointer replay. The layout tests also verify the root extent's independence from unreachable arena slots.

Still open: element-local `scrollTop`/`scrollLeft` and `scrollTo`/`scrollBy` semantics, nested scroll offsets through paint/projection/hit testing, wheel targeting/scroll chaining, asymmetric clipping in paint, transformed overflow bounds, negative/RTL origins, native horizontal root scrolling, and same-turn relative scrolling after an uncommitted extent change. These are not claimed as completed by the root-range fix.
