# Official WPT reftests

rENDER uses the official `web-platform-tests/wpt` repository as an external
checkout. It is not vendored into this repository and is pinned to:

```text
c7fdee80f3f17b4e9813964916afdfd57ace863f
```

Fetch a pinned checkout into the gitignored cache:

```powershell
powershell -File tools/wpt/fetch-wpt.ps1
```

This downloads the GitHub codeload tarball for revision
`c7fdee80f3f17b4e9813964916afdfd57ace863f` and extracts only `css/`, `dom/`,
`html/`, `resources/`, `common/` and `fonts/`. Roughly 400 MB on first run;
later runs are offline.

Two host-specific notes, both verified here:

- **Do not use `tools/fetch-wpt.ps1`.** It drives `git` against github.com, and this
  machine's global git config forces
  `http.https://github.com.proxy=socks5://localhost:10808`, a proxy that is not
  running. Every git operation against GitHub fails. `tools/wpt/fetch-wpt.ps1`
  uses plain HTTPS and works.
- **Use `powershell`, not `pwsh`.** Only Windows PowerShell 5.1 is installed.

Then run it and read the figure out of the results file:

```powershell
powershell -File tools/wpt/run.ps1 -Areas dom,html
```

Measurements, mechanisms and reproduction steps live in `tools/wpt/FINDINGS.md`; **do not duplicate
its numbers here.** A number in this file that disagrees with that one is a bug in whichever is
wrong, and the results file is the source.

## Two runners answer two different questions

**The shared reftest runner has core and browser Rust integration-test entry points.** It
discovers local official HTML tests declaring `link rel="match"` and runs each pair through
render-core's deterministic `Document` pipeline, comparing rendered output against the reference.
That is a **pixel** question. The core entry uses `NoGlyphMasks` for font-free reference tests;
`crates/render-browser/tests/wpt_reftests.rs` uses the production `SystemFontBackend` for
actual shaped text and glyph rasterization. The two profiles must not be compared as the same
measurement.

```powershell
cargo test -p render-core --test wpt_reftests -- --ignored --nocapture
```

Select a subset through the environment:

| Variable | Effect |
| --- | --- |
| `RENDER_WPT_ROOT` | the WPT checkout directory |
| `RENDER_WPT_TEST` | run one test, with `RENDER_WPT_REFERENCE` naming its reference |
| `RENDER_WPT_MANIFEST` | restrict discovery to a manifest of pairs |

**The conformance runner is `tools/wpt/`**, and it answers a different question: not "does the
rendered output match" but "does the engine give the right answer to the test's assertions". It
covers `dom/` and `html/`. Its CSS testharness adapter is still incomplete: `testcss.js` is an
iframe driver and the adapter hosts one document. Static CSS reftests run separately as below.

So both statements are true and they are not in tension: **the reftest runner exists and answers a
pixel question, and it is no longer the only runner.** An earlier version of this file said the
suite "has never actually been executed" - that is no longer true. The suite is fetchable and has
been run; `tools/wpt/FINDINGS.md` holds the output.

## What a WPT number from this repository does and does not mean

The runner reports **four** result categories - engine defect, acceptable difference, unimplemented
feature, harness limitation - and **never sums them**, because a missing API and a wrong answer mean
opposite things. Every percentage is printed with its denominator beside it, and the denominator
that usually matters is the **executable** population rather than the scored one.

**A pass with zero assertions evaluated is scored as a skip, not a pass.** That is not a detail: an
earlier run of this very runner reported a clean 7.4% in which *every* pass was vacuous, because the
result sink read a field WPT does not define and so every assertion count was zero. It was caught
only by noticing that two counters held the same number. The count now comes from wrapping the
assertions. The runner also has a negative control, and **the control exercises tree mutations
only - it says nothing about the error-count comparison.**

## Recorded figures

Produced by `tools/wpt/` at revision `c7fdee80f3f17b4e9813964916afdfd57ace863f`. **Every percentage
is stated with the denominator it belongs to**, because the three differ by more than an order of
magnitude and averaging them would be a lie.

| area | scored | executable | pass | rate |
| --- | --- | --- | --- | --- |
| `dom/` | 559 | 297 | 32 | **10.8%** (32/297) |
| `html/` | 5,403 | 2,520 | 165 | **6.5%** (165/2,520) |
| **combined** | **5,962** | **2,817** | **197** | **7.0%** (197/2,817) |
| `css/` testharness | 26,614 | - | - | not measured by this historical assertion runner |

Also in that run: 31 errored, 8,060 skipped, **0 passes with zero assertions evaluated**, and 1,684
tests with no assertion site at all - reported, never scored.

The categories do not sum, and the split is the useful part: **664 engine defect, 3,837
unimplemented feature, 4,691 harness limitation, 0 acceptable difference.** The largest single
mechanisms are 1,564 lacking canvas, 630 lacking a nested browsing context, and 638 host objects
not initialising Web IDL defaults - **and that last one is one change per interface rather than 638
changes**, because every default is declared in the interface's IDL.

**1,046 failures are unclassified** - real, unnamed, and the first thing to read after the two
defect mechanisms. There is no `engine_location` recorded for any of them, because the cascade does
not retain a declaration's origin.

| Variable | Effect |
| --- | --- |
| `RENDER_WPT_ROOT` | the WPT checkout directory |
| `RENDER_WPT_TEST` | run one test, with `RENDER_WPT_REFERENCE` naming its reference |
| `RENDER_WPT_MANIFEST` | restrict discovery to a manifest of pairs |

## Selected visual WPT gate (2026-12-24)

The Linux production-font runner is now mandatory in CI for the complete official
`css/css-display` local `rel=match` pair set: 213 pairs among 390 HTML-like candidates
at the pinned revision. The Git-tree discovery script fails on a missing checkout,
missing pair, unsafe reference, or duplicate. A recorded baseline does not turn
failures or unsupported cases into passes. Each case reports `WPT_RESULT` and the
summary includes pass, fail, unsupported, skip, crash and infrastructure counts.

Measured on master `2ee3157a` before and after the generic transparent generated-content
layout correction, using the same runner/profile and official pairs:

| Selected area | Total | Before pass / fail / unsupported / crash | After pass / fail / unsupported / crash |
| --- | ---: | --- | --- |
| CSS Display | 213 | 19 / 5 / 187 / 2 | 22 / 4 / 187 / 0 |
| CSS Box | 67 | 2 / 15 / 50 / 0 | 2 / 15 / 50 / 0 |
| CSS Position | 250 | 11 / 12 / 227 / 0 | 11 / 12 / 227 / 0 |

No skip or infrastructure errors, no lost pass, and the same 530 exact pairs in
both runs. This is **not whole WPT coverage**. CSS Box and Position numbers are
local measured baselines, not yet CI gates. The prior font-free renderer could
not provide these same text comparisons. CI uses the real browser fonts and
checks the complete Display baseline at `crates/render-browser/tests/wpt-css-display-baseline.tsv`.
All three official `display-contents-before-after-00{1,2,3}.html` pairs must also
pass in strict mode (001 was a pixel mismatch; 002 and 003 panicked previously).
The product headless CLI separately rendered 002 and its official reference
at 800×600 with zero differing pixels; before the repair, that CLI panicked.

To reproduce with the official Git checkout (marker plus actual HEAD):

```bash
python3 tools/wpt/discover-reftests.py --root "$WPT" --area css/css-display --output /tmp/display.tsv
RENDER_WPT_ROOT="$WPT" RENDER_WPT_MANIFEST=/tmp/display.tsv \
  RENDER_WPT_BASELINE="$PWD/crates/render-browser/tests/wpt-css-display-baseline.tsv" \
  cargo test --release --locked -p render-browser --test wpt_reftests -- --ignored --exact official_wpt_reftests --nocapture
```

Inspect `.github/workflows/rust.yml` for the exact checkout and Linux font setup.
The gate rejects crashes, infrastructure failures, lost passes, fail-to-unsupported
changes and any pair-set change. The default runner without a baseline still fails
on pixel mismatches. `RENDER_WPT_REQUIRE_PASS=1` requires every selected pair to pass;
it cannot be combined with a baseline. Omitting even one baseline pair fails the gate.

## Grid alignment extension (2026-12-24)

The selected visual gate now also measures all 165 official local `rel=match`
pairs in `css/css-grid/alignment` (489 HTML-like candidates). The same
production-font profile and official pin apply. Before/after comparisons on
master `aff87558` and its fixed-track block-axis content-distribution correction:

| Selected area | Pairs | Before pass / fail / unsupported | After pass / fail / unsupported |
| --- | ---: | --- | --- |
| Flexbox alignment | 3 | 0 / 0 / 3 | 0 / 0 / 3 |
| Flexbox flex-lines | 4 | 0 / 3 / 1 | 0 / 3 / 1 |
| Flexbox abspos | 32 | 5 / 6 / 21 | 5 / 6 / 21 |
| Grid alignment | 165 | 16 / 52 / 97 | 18 / 50 / 97 |
| Grid items | 169 | 3 / 18 / 148 | 3 / 18 / 148 |
| Grid abspos | 149 | 11 / 83 / 55 | 11 / 83 / 55 |

All 522 pairs and the previous 530 Display/Box/Position pairs have identical
before/after coverage, no lost pass, and no skip, crash or infrastructure failure.
Only Grid alignment is newly gated; the other five subareas are measured local
baselines. Fixed-track `align-content` now distributes definite block free space,
including original gaps, spanning items and single-track fallbacks. Intrinsic
track stretch, overflow alignment, vertical writing and other Grid gaps remain
open. The two official `grid-align-content-{end,space-between}-001.html` cases
now pass in strict mode and the product headless CLI shows zero pixel differences
against their references (before: 5,000 and 2,550 differing pixels, respectively).

The new complete baseline is `crates/render-browser/tests/wpt-css-grid-alignment-baseline.tsv`.
Reproduce using the same command above with area `css/css-grid/alignment` and
that baseline. Neither the selected Grid gate nor the combined 378 selected
pairs represent full Flexbox/Grid or WPT conformance.

## Flexbox positioned-child static alignment extension (2026-12-24)

All 32 official local `rel=match` pairs in `css/css-flexbox/abspos` (87 HTML-like
candidates) now form the third selected mandatory visual gate. On master `fbeacf9`
with the same pinned static production-font runner, the outcome was 5 pass,
6 fail, 21 unsupported. With the generic static rectangle alignment correction:
**11 pass, 0 fail, 21 unsupported**, no skip, crash or infrastructure failure.
The previous 1,052 exact pairs across nine selected subareas were re-measured;
only the six previously failing Flexbox abspos pairs changed, all to pass, and
no coverage or prior pass was lost.

The repaired behavior is independent auto-inset axis alignment of an out-of-flow
child's margin box in a flex parent's content box, without using that box as its
actual positioning containing block. It preserves explicit inset precedence,
handles positioned ancestor padding vs flex content, fixed and auto margins,
justify-content versus align-self, RTL/reversed axes, and viewport-fixed descendant
anchoring. It does not implement all positioned sizing, overflow/safe alignment,
vertical writing modes, or interactive WPT testharness cases. All six newly passing
static reftests are required in strict mode, separately from the complete
`crates/render-browser/tests/wpt-css-flexbox-abspos-baseline.tsv` gate.
The combined selected gate covers 410 official pairs, not the whole WPT suite.

## Float percentage-width correction (2026-12-24)

A float's available horizontal band can shrink around earlier floats, but its
percentage width, min/max constraints and percentage box edges must still
resolve against the full containing block. The narrow sizing correction keeps
that basis separate and limits only auto shrink-to-fit width by the available
band. All three reduced geometry regressions passed along with 16 existing
float tests. No WPT denominator or tolerance was changed.

The complete official `css/css-flexbox/flex-lines` subarea has four local match
pairs: **0 pass, 3 fail, 1 unsupported** both before and after this correction.
The official column-reverse test/reference mismatch decreased from **75,178 to
290 pixels** in the native 800×600 product entry point and the static visual
runner. Reference float widths are now equal (266.666px each) rather than
266.666 / 177.778 / 118.519px from repeated percentage reduction. The residual
is one column of pixels at x790, caused by distinct tiny fractional right edges
entering the current solid-rect raster floor/ceil coverage. Actual Chrome for
Testing 159 headless on the same pinned local test/reference yields zero
pixel differences. The strict rENDER pair **still fails**; device-pixel snapping
and transformed/alpha/clip behavior need their own evidence before any paint
change. The other two failed pairs have independent nested-float clearance
problems. This change is a semantic layout improvement, not a promoted visual
WPT pass.

## Selected CSSOM View script geometry gate

The static reftest gate above remains unchanged. A separate product-level
probe runs three files from the **same** pinned official WPT checkout through
the actual `render-headless` binary, the original `testharness.js` and
`testharnessreport.js`. Only a completion callback is registered before the
original test scripts, and actual harness results are read from the serialized
DOM. The test and resource bytes are checked against Git's pinned objects.

```sh
git -C "$RENDER_WPT_ROOT" sparse-checkout add css/cssom-view
cargo build --release --locked -p render-browser --bin render-headless
python3 tools/wpt/probe-cssom-view.py --binary target/release/render-headless \
  --suite "$RENDER_WPT_ROOT" --out /tmp/render-cssom-view-results
```

Measured on the exact pinned revision c7fdee80f3f17b4e9813964916afdfd57ace863f
(three complete files, 17 official subtests):

| Official file | Before | After |
|---|---:|---:|
| `pt-to-px-width.html` | 0/1 | 1/1 |
| `cssom-getBoundingClientRect-002.html` | 1/1 | 1/1 |
| `subpixel-sizes-and-offsets.tentative.html` | 0/15 | 9/15 |
| **Selected total** | **1/17** | **11/17** |

The six remaining assertions fail for unimplemented offsetLeft/offsetTop and
element scrollTo. The gate requires every previous/promoted pass, the exact
complete selected subtest population, no script/resource/harness timeout or
missing results. Known assertion failures remain visible in results.json.
This is **not** a full CSSOM View score.

The same actual local page, viewport and font on Chrome for Testing 159 and
rENDER proved first parser-script reads of a 120px border box and 112px client
box (previously zeros), synchronous mutation to 180/172 (previously stale
120/120), and actual nested scroll extent 350×160 (previously incorrectly
200×80), with correct values after requestAnimationFrame. A native X11 click
changed the width to 220/client212 in the very same handler, not just after
a background render. Geometry now resolves the shared cascade/layout phase
only on a dirty DOM revision or resource/viewport/interaction invalidation,
using actual platform fonts, not a JS-side guessed size. A clean read uses the
committed snapshot. The native renderer's mutable document font table is
separate from the synchronous provider's table.

Limitations: nested scrolling still does not visually move child content or
its viewport rect (after scrollLeft=25/scrollTop=30, Chrome reports 17,152
but rENDER remains 42,182), offset coordinates, transforms, full fragmented
inline boxes, root viewport special cases and CSSOM computed-style flushing
are separate work. The final-tree geometry index also excludes abandoned
flex/grid sizing-pass fragments: the actual painted card descendants in a
nested feed are at successively different positions, not all at their stale
tentative y87; legitimate split boxes retain their real rectangles and union.
An additional genuine scrollport extent gap is tracked separately: a container
query fixture with a 219px border box and a 350px overflowing child reports
211px scrollWidth in rENDER versus 366px in Chrome (which includes trailing
padding); its used negative end margin obscures the child's border edge in the
current scrollport solver. A simpler empty 350px wide child inside a 200px
border-box scroller reports 196px instead of 350px; the presence of an inline
text descendant can incidentally expose the missing width. This remains an
explicit expected current failure:
`cargo test -p render-browser --test headless_runner headless_cssom_empty_overwide_child_contributes_its_border_extent -- --ignored --exact`.
The ordinary external-CSS sync geometry test uses the independently verified
nonempty scroller scenario. The new geometry path reports actual existing
layout extents, not invented spec-conformant values. No claim is made that arbitrary geometry APIs or all
real sites are fully correct.

## Scope

This adapter covers official static reftests. It does not claim full WPT
conformance: testharness JavaScript, navigation, network resources, downloadable fonts (including Ahem),
interactive/manual tests, and other browser harness features are classified
as unsupported or skipped by the static paths. Those suites require a
browser-level WPT product adapter rather than a reduced fixture set.

For debugging one pair without discovery:

```powershell
$env:RENDER_WPT_ROOT = "C:\Users\Elyar\Desktop\wpt"
$env:RENDER_WPT_TEST = "css\path\to\test.html"
$env:RENDER_WPT_REFERENCE = "css\path\to\reference.html"
cargo test -p render-core --test wpt_reftests official_wpt_reftests -- --exact --ignored --nocapture
```
