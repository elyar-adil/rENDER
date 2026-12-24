# Progress and Current State

This page is a pointer and a working inventory. It is not the log.

- **`HANDOFF.md`** is the chronological record. Newest section first; each entry records
  what shipped, what was measured, and what was deliberately left undone.
- **`docs/visual_fidelity_gaps.md`** is the evidence register. Every capability that is
  parsed-but-not-consumed, computed-but-dropped, or absent entirely, with a `file:line`
  citation and, where possible, a count measured over the real stylesheet corpora in
  `.diag/`. Read this before concluding that a CSS property "is supported".
- **`docs/generic-browser-todo.md`** is the law, including the rule that a gap gets
  implemented forward and never removed.
- **`docs/real_site_acceptance.md`** describes the offline real-site acceptance
  contract: which structural properties of a real page must hold, with no Internet
  access.

## Verified baseline

Measured on the working tree at `a6c39f0` plus the 2026-10-22/23 gate-repair and
interaction-state changes (committed as `e05c2f1`), with the counts re-run after the
2026-10-29 focus work:

| Check | Result |
| --- | --- |
| `cargo test --workspace` | all targets ok, 0 failed; test262 self-tests 10 passed, 1 ignored |
| test262 conformance gate (release) | 90,765 / 103,199 variants = 88.0%; 264 buckets ok; 6 timeout, 0 crash; 865.67 s |
| `render-js` unit tests | 1,157 passed |
| `render-core` unit tests | 348 passed |
| `render-layout` unit tests | 306 passed, 1 ignored |
| `render-browser` unit tests | 198 lib + 102 app tests passed |
| site-neutrality gate | 9 rules, 269 Rust files, 60 self-test checks, 25 advisory findings, exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |

These numbers are the arbitration baseline. When an agent reports a pass count, check
it against the crate's own previous count rather than taking the report at face value.

### 2026-12-23 Linux / Rust 1.99 re-verification

| Check | Result |
| --- | --- |
| `cargo test --workspace` | 3,474 passed, 2 failed, 4 ignored across 29 targets. The two failures are both in `render-net --test connect_budget` (`a_dead_address_costs_only_the_connect_budget`, `every_request_reports_a_terminal_outcome`): the sandbox's transparent HTTP proxy answers RFC 5737 `192.0.2.1` with `502 server: ingress` or a `ResponseHeaders` timeout instead of letting TCP connect fail. No engine test failed. |
| `render-css` lib | **344 passed** (4 new `::part()`/`exportparts` tests) |
| `render-browser` lib | **249 passed** (Linux CJK family alias fix makes `normal_line_height_follows_the_selected_face` pass) |
| `cargo fmt --all --check` | clean |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean on Rust 1.99 after adapting 112 new-lint sites (mostly `assert_is_empty` in tests) |
| site-neutrality gate | 0 blocking violations, 32 advisory findings, 325 Rust source files |

## WPT-first roadmap and real-site acceptance (2026-12-24)

- CSSOM View: actual shared layout-only dirty-read flush fixes first-parser and
  same-handler geometry, distinguishes used border/client/scroll dimensions,
  and preserves real font/layout context. Native trusted click and Chrome
  oracle verified immediate size reads; selected pinned official script gate
  improves from 1/17 to 11/17, with all six remaining failures reported.
  Nested visual scrolling, offset coordinates, transforms and root/fragment
  special cases are still open; see `docs/wpt.md`.
- Scrollable overflow: reachable nonempty border edges no longer disappear
  behind a negative used end margin. Actual empty-child geometry matches
  Chrome 350×160 (previously 196×160), nested clipping retained. The pinned
  complete negative-margin file improves 0/4→3/4; expanded selected script
  gate 14/26, with unresolved visible overflow, trailing padding and earlier
  CSSOM failures all reported. Actual nested scroll displacement remains open.
- Prioritize actual WPT behavior and reusable browser primitives over site-specific
  workarounds. The first mandatory selected visual gate is 213 CSS Display pairs:
  22 pass, 4 fail, 187 unsupported, 0 crash or infrastructure failures, at the
  pinned official revision. Three transparent generated-content pairs now pass.
  The second mandatory selected area is 165 CSS Grid alignment pairs (18 pass,
  50 fail, 97 unsupported, 0 crash/infra), with two fixed-track block-axis
  distribution cases now passing. The third is CSS Flexbox abspos (32 pairs,
  11 pass, 0 fail, 21 unsupported, 0 crash/infra): six static-position alignment
  cases now pass. CSS Box (67), CSS Position (250), and four additional
  Flexbox/Grid subareas have measured local baselines; expand gates with
  comparable evidence and no lost coverage. Float percentage sizing now keeps
  the full containing-width basis despite narrower float bands; the official
  column-reverse reference mismatch fell from 75,178 to 290 pixels, still
  failing exact visual comparison (separate raster subpixel issue).
- Next priorities: shared layout/cascade/painting, real web fonts and resource
  loading, DOM events/forms, and the actual browsing-context/testharness adapter.
  A green selected regression gate is not full WPT conformance. Keep unsupported
  cases and actual failures visible; never shrink the denominator to raise a score.
- Daily-site acceptance targets: YouTube, X, Bilibili, Zhihu (知乎), and ChatGPT.
  Require real page startup, readable and correctly positioned UI, scrolling,
  input and navigation, common media and required Web APIs, and measured loading,
  interaction and resource performance against mainstream browsers. Use generic
  fixtures and permitted recorded pages first, then live tests where access is
  available. Cloud network restrictions prevent claiming live-site success from
  offline fixtures alone. Record the test environment and evidence separately.

See `docs/wpt.md` for exact revision, measurement profile, coverage and commands.

## Diagnostic tools

Headless HTML-to-pixels and layout probes. All are `cargo run` targets.

| Command | What it answers |
| --- | --- |
| `cargo run -p render-core --example layout_chain_diag` | computed style and fragment rect for an element's ancestor chain, by class name; supports `URL_SUBSTR=CSS` for multi-file mapping. The single most useful tool when a real page lays out wrongly. |
| `cargo run -p render-core --example css_probe` | whether one stylesheet takes effect, by progressive-prefix probing |
| `cargo run -p render-core --example dom_dump` | serialises the DOM back to HTML after scripts have run, so a post-JS DOM can be replayed offline |
| `cargo run -p render-core --example js_probe -- <file.js>` | JS regression probe set |
| `cargo run -p render-core --example jquery_bisect` | bisects a script to the first offset that breaks |
| `cargo run -p render-core --example baidu_diag` | offline page replay against a local `manifest.txt` |
| `cargo run -p render-core --example hao123_diag` | same, for hao123 |
| `cargo run -p render-core --example bilibili_layout_diag` | carousel and card geometry probes |
| `cargo run -p render-js --example qq_bundle_probe` | runs a large production bundle offline and reports the first failure with its byte offset |
| `cargo run -p render-js --example bilibili_diag` | offline bundle replay with stack traces |
| `cargo run -p render-css --example css_corpus` | parses every stylesheet in `.diag/**` and reports rules parsed vs dropped |
| `cargo run -p render-net --example fetch_bench` | transport timing for a URL list |
| `cargo run -p render-net --example connect_probe` | per-address connect behaviour |
| `cargo run -p render-browser --bin render-perf -- --fixture all` | headless performance distributions |

## Debug switches

All verified live. These are the supported observability seams; prefer them over adding
a new print statement.

| Variable | Effect |
| --- | --- |
| `RENDER_DEBUG_FRAME=1` | per-frame render pipeline diagnostics: stylesheet count, computed style count, fragment count, display item count, content height, and per-image fragment rects |
| `RENDER_DUMP_FRAME=<path>` | write each frame as a PPM. Convert with `python3 tools/ppm2png.py <in.ppm> <out.png>` |
| `RENDER_STAGE_TIMING=1` | per-stage timing during document render |
| `RENDER_JS_TRACE=1`, `RENDER_JS_DEPTH=1`, `RENDER_JS_BINDINGS=1` | JS execution trace, depth budget, and binding trace |
| `RENDER_JS_GC=1` | force JS garbage collection reporting |
| `RENDER_JS_FRAME_OFFSETS=1` | include frame offsets in JS errors |
| `RENDER_TRACE_STRING=1`, `RENDER_TRACE_NATIVE=1` | narrow JS traces for string and native dispatch |
| `RENDER_DEBUG_INTRINSIC=1` | intrinsic sizing trace in the inline solver |
| `RENDER_DIAG_STACK=1` | stack traces in the bilibili replay |
| `RENDER_DIAG_CAROUSEL=1`, `RENDER_DIAG_CARD=1` | carousel and card probes |
| `RENDER_DIAG_BASE=<url>` | base URL for the offline page replays |
| `RENDER_DUMP_INLINE=1` | export failing inline scripts from a replay |
| `RENDER_DIAG_FRAGMENTS=<n>` | fragment dump limit |
| `RENDER_PERF_DIAG=1` | extra `render-perf` diagnostics |
| `RENDER_FONT_STATS=1` | per-backend resolve/face/measure/shape cache counters and timings, printed when the font backend drops |
| `RENDER_DEBUG_COMPOSITOR=1` | why the retained scroll compositor accepted or refused a scene (layer count or first refusal reason) |
| `RENDER_DEBUG_COMPOSITOR_COMPARE=1` | in `render-headless`, compare retained compositor output with the complete raster at scroll 0/200/600 |
| `RENDER_DEBUG_COMPOSITOR_SCROLL=1` | time 32 consecutive 16px scroll composites on the retained scene |
| `RENDER_DEBUG_COMPOSITOR_DUMP=<dir>` | write composited/full PNG pairs during comparison |
| `RENDER_COMPOSITOR_EXACT_ALPHA=1` | replay translucent bands per item for bit-exact output (slower); default caches them with ≤1 channel rounding |
| `RENDER_RASTER_PROFILE=1` | per-command raster totals, layer scan/claim accounting, and pop-effect timings |
| `RENDER_NET_LOG=1`, `RENDER_NET_SLOW_MS=<n>` | transport request logging and the slow-request threshold |
| `RENDER_TEST262_*`, `RENDER_WPT_*` | conformance-runner configuration; see `docs/test262.md` and `docs/wpt.md` |

## Claims that were checked and found false

Kept so nobody spends a session re-chasing them. Each was verified against the code, not
against an older report.

- **Gradients are painted.** `parse_background_image` consumes the nested block only for
  validation and returns the raw source text via `slice_from(start)`
  (`crates/render-css/src/properties.rs:1729`); `crates/render-core/src/paint/display_list.rs:929-975`
  builds real `LinearGradient` and `RadialGradient` commands.
- **`calc()`, `min()`, `max()`, `clamp()` are supported**
  (`crates/render-css/src/length.rs:316-323`).
- **Cascade layers are fully supported**, including `@layer` statements, `@layer` blocks
  and `revert-layer` (`crates/render-css/src/stylesheet.rs:22-88`, `cascade.rs:879`).
- **`:is()`, `:where()`, `:not(<list>)` and `:has()` are supported**
  (`crates/render-css/src/selector.rs:665-668`).
- **`srcset` is supported**, including `sizes` and both the `w` and `x` descriptors
  (`crates/render-core/src/image.rs:952-1152`).
- **`document.cookie` is implemented** - the `document.cookie` accessor and setter in
  `crates/render-js/src/runtime/eval.rs` (cite the symbol, not a line number: that file
  is under active edit and the line numbers move every session).
- **Page `fetch()` and XHR were same-origin only.** They were not: the shell attached the
  browser's cookies to cross-origin page requests and handed their bodies to the page. CORS
  now applies (`crates/render-browser/src/cors.rs`), and cross-origin requests carry no cookies.
- **`localStorage` is not persisted, so a reload starts empty.** The old `storage.rs` comment
  said so, but WHATWG HTML 11.2 requires origin persistence. The host now seeds and records
  each origin's area (`crates/render-browser/src/profile.rs`).
- **`render-dom` is namespace-ready** (`Namespace`, `ElementData.namespace`,
  `create_element_ns`, and HTML-only lowercasing at `render-dom/src/lib.rs:192,209,502,726`).

And one that is only half true, so it is easy to get wrong in either direction:

- **Video stops at the bitstream layer.** The MP4 demuxer and the H.264 bitstream work
  are real - `avcC` parsing, NAL classification, SPS dimension extraction, Annex-B
  conversion. The entropy decode and reconstruction are not, and the shipped default is
  still `PlaceholderDecoder`, so no site ever presents a decoded frame.
