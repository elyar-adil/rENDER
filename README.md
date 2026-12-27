# rENDER

`rENDER` is a self-contained browser engine written in Rust.
It does not delegate HTML, CSS, JavaScript, layout, or painting to Chromium or a
system WebView. Parsing, cascade, layout, and painting live in this repository
and are readable end to end.

## Desktop preview and engine measurements

See the [December 2026 engine report](docs/engine-progress-2026-12-27.md)
for the measured renderer changes, official suite results and real-page
limitations. The [layout and memory report](docs/layout-memory-2026-12-27.md)
includes Windows desktop measurements and a repeatable closure benchmark.
The project targets full WPT and Test262 conformance and a
smaller, faster browser than Chrome and WebKit. These remain open goals.

On Windows, extract the whole ZIP and double-click `render-browser.exe`.
It opens the browser window directly. Keep `dav1d.dll` beside the executable.
Use `render-headless.exe` for command-line automation.

Use the three-dot button or **Alt+F** to open the desktop menu and select
Settings. Arrow keys move the highlight, Enter activates it and Escape closes
the menu. Right-click a selection to copy it, or a link to copy its address.
Password inputs disable copying. A page can cancel its context menu event.
Use **Ctrl+Shift+T** (**⇧⌘T** on macOS) or the menu to reopen a closed tab.
Each window remembers up to 16 destinations and their tab positions in memory.
Reopening reloads the destination without replaying a form submission.

The native Windows and macOS builds can send progressive MP4 AAC-LC audio to
the default output device. The headless runner and Linux build have no audio
sink. Multi-track streaming and general video-site playback remain incomplete.

## Historical Completion Snapshot

**As of 2026-09-01.** These are engineering estimates for the browser reaching
the project's minimum usable scope. They are not WPT, test262, or
web-compatibility pass rates; `100%` means the currently planned browser scope
is implemented and covered well enough to maintain. They also age quickly - for
the current, evidence-backed view of what is actually missing, read
[`docs/visual_fidelity_gaps.md`](docs/visual_fidelity_gaps.md), which records
capabilities that are parsed but never consumed, or computed and then dropped.

| Component | Completion | Current boundary |
| --- | ---: | --- |
| HTML parsing and encoding | 80% | Tokenization, tree construction, recovery, common Chinese encodings, and the html5lib/WPT tree-construction corpus at **97.55% (7,196/7,377)** work; the remaining 41 engine defects are old processing-instruction expectations and scripted fixtures. |
| DOM, events, and forms | 45% | Tree mutation, selectors, common events, inputs, GET submission, live Selection/Range APIs, and iframe realms work; broad Web APIs, selection paint/caret wiring, and full event coverage remain. |
| CSS syntax, selectors, and cascade | 50% | Common selectors, specificity, inheritance, custom properties, major value grammars, modern color functions, `light-dark()`, per-element `color-scheme`, `@starting-style`, horizontal-tb logical box properties, `::part()`/`exportparts` across nested shadow trees, `@font-face` conditional gating with HTTP(S)/local loading and WOFF/WOFF2 decoding, and `font-display` timing work; horizontal logical sizing also works. Vertical writing modes, logical scrolling and broad CSS coverage remain. |
| Layout | 55% | Block/inline, floats, positioned boxes, flex, grid, table, overflow, common sizing, CSS 2.1 ?8.3 margin collapsing, horizontal RTL/bidi, full horizontal-tb RTL block/flex/grid/table mirroring, CSS logical box properties, `text-indent`/`letter-spacing`/`word-spacing`, and `content-visibility: hidden` work; vertical writing modes, intrinsic sizing, off-screen `content-visibility: auto`, and remaining RTL table-column details remain. |
| Painting and images | 62% | CPU display lists, backgrounds, borders, clipping, opacity, transforms, common raster images, nested iframe surfaces, a retained banded scroll compositor with fixed/sticky/affine and filter/mask effect surfaces, a dedicated compositor worker, a wgpu/D3D12 swapchain presenter with softbuffer fallback, SVG filter/use primitives, and a separable box-shadow mask path work; nested sticky, non-normal blend modes, animation-timeline composition and remaining SVG filter primitives remain. |
| JavaScript runtime | 18% | Common script execution, DOM mutation, promises, timers, events, immutable/transferable ArrayBuffer APIs, and a 1.34-2.27x faster call path work; a pinned release Test262 run on 2026-12-27 passed 91,781/103,199 variants (88.94%) before the subsequent constructor changes. |
| Network and resources | 62% | TLS HTTP(S), redirects, cookies, gzip/Brotli, CSS, scripts, images, lazy-image sources, RFC 9111 `Vary`, 304 revalidation, and TLS-ALPN HTTP/2 with a multiplexed per-origin pool and HTTP/1.1 fallback work. CORS covers simple and preflighted requests with credential checks. HTTP/2 over proxies and service workers remain. |
| Browser shell and interaction | 58% | Native window, tabs, address editing, history, scrolling, links, forms, DPI-aware painting, GPU-presented compositing, progressive frame commits, and an iframe screenshot path work; accessibility, selection caret painting and broader input remain. |
| **Overall minimum usable browser** | **50%** | Enough infrastructure exists for iterative real-site compatibility work; recent measured fixes target commit starvation, JS call throughput, box-shadow raster and HTTP/2 multiplexing, but this is not a claim of general web compatibility. |

## Desktop downloads

The [Desktop builds Action](https://github.com/elyar-adil/rENDER/actions/workflows/desktop.yml)
produces native preview artifacts for Windows x64, Linux x64, macOS Apple Silicon
and macOS Intel, without publishing a GitHub Release. Open a successful run and
download the artifact matching your OS/CPU. See [desktop packaging](docs/desktop-packaging.md)
for formats, installation prerequisites, and signing/verification details.

## Quick Start

The native browser opens a window and presents the CPU surface produced by
`render-core`. With no argument it displays the built-in new-tab page:

```bash
cargo run --release -p render-browser
```

To open a local HTML file or a network page directly:

```bash
cargo run --release -p render-browser -- example/index.html
cargo run --release -p render-browser -- https://example.com/
```

The native chrome provides tabs, an editable address bar, history controls,
window controls, dark-theme colors, and fractional-DPI painting. HTTP/HTTPS
documents load on background workers; HTML encoding detection and external
stylesheets flow into the same DOM/style/layout/paint pipeline.

### Native AVIF prerequisite

`render-core` decodes AVIF through `image`'s `avif-native` feature, which links
the system `libdav1d` through `system-deps`. A machine without `dav1d` fails in
`dav1d-sys`'s build script with `The pkg-config command could not be found`
(or a version error), before any rENDER code runs.

Use one of these setups:

- Install `pkg-config` and `dav1d` for the target toolchain. With vcpkg:
  `vcpkg install dav1d:x64-windows`, then put the vcpkg `lib/pkgconfig`
  directory on `PKG_CONFIG_PATH` and its `bin` directory on `PATH`.
- Or point `system-deps` at an existing dav1d build by setting
  `SYSTEM_DEPS_DAV1D_NO_PKG_CONFIG=1`, `SYSTEM_DEPS_DAV1D_LIB=dav1d`,
  `SYSTEM_DEPS_DAV1D_SEARCH_NATIVE=<prefix>\lib`,
  `SYSTEM_DEPS_DAV1D_INCLUDE=<prefix>\include`, and adding `<prefix>\bin` to
  `PATH` so the loader finds `dav1d.dll`.

The release binary loads `dav1d.dll` at startup. Keeping a copy next to
`target\release\render-browser.exe` (or `<prefix>\bin` on `PATH`) makes a
direct launch independent of the current shell.

## Headless page screenshots

`render-headless` loads a page through the same network, style, script, image
and font resource loaders as the native shell, but never creates a window or a
graphics surface. It writes the final composited frame as a PNG at
`width * dpr` by `height * dpr` device pixels:

```bash
cargo run --release -p render-browser --bin render-headless -- \
  --url https://www.example.com/ --out /tmp/page.png \
  --width 1180 --height 780 --dpr 2 --wait-ms 10000 --print-health
```

For audits, omit `--out` to skip PNG encoding and the extra RGBA copy. The
engine still renders the page. Choose one or more outputs with distinct paths.

| Flag | Output |
| --- | --- |
| `--out PATH` | Composited PNG |
| `--dump-dom PATH` | Serialized final DOM |
| `--health PATH` | JSON with readiness, resource counters, surface dimensions and element border boxes |
| `--print-health` | The same JSON on stdout |

```bash
cargo run --release -p render-browser --bin render-headless -- \
  example/index.html --health health.json --dump-dom final.html --fail-on-timeout
```

Use `--proxy ADDR` (or `direct`) to configure network access. `--wait-ms` sets
the settle budget. A single JavaScript turn can overrun it. By default a
timed-out run still succeeds if it writes the requested outputs. With
`--fail-on-timeout` it writes those outputs first, then exits with status 2.

## Performance Measurements

Use the headless, deterministic `render-perf` binary to measure the stable
HTML-to-pixels pipeline without opening a window or accessing the network. It
emits one JSON document suitable for saving as a CI artifact:

```bash
cargo run --release -p render-browser --bin render-perf -- --fixture generated --iterations 20
cargo run --release -p render-browser --bin render-perf -- --fixture all --iterations 20 > perf.json
```

The report separates HTML parsing, first render, end-to-end first-visible work,
and repeated scroll renders. It deliberately excludes network, cache, native
presentation, and JavaScript execution so evolving web-compatibility work does
not invalidate renderer baselines. The platform font table is loaded once, as
the browser loads it, so the numbers measure steady-state rendering rather than
process start-up. Pull requests run a small generated-fixture
smoke benchmark; scheduled and manually dispatched workflow runs cover all
fixtures and retain the JSON report as an artifact. Record a release-build
baseline before comparing changes; the current performance target is at least
30% lower `first_visible` p95 on the same machine, not an already-claimed
result.

To alternate baseline and candidate runs on the same machine, save the
previous release binary and use the paired benchmark. The JSON includes the
raw reports, median timings and any differences in output counts.

```bash
python3 tools/compare_render_perf.py --baseline ./render-perf-old --candidate target/release/render-perf > pairs.json
```

The browser also keeps a conservative private HTTP cache (32 MiB memory
budget) for explicitly fresh anonymous responses and revalidates stale entries
with `ETag`/`Last-Modified`. The 512 MiB disk-cache store, checksummed atomic
records, generation-safe clearing, and settings-page status are hosted on a
dedicated I/O worker; browser resource read-through/write-back remains a
staged integration boundary while the renderer continues to evolve.

## Development

On Linux, the platform font integration tests require real installed Latin and CJK
faces, not only a generic fallback. On Debian/Ubuntu install
`fonts-dejavu-core fonts-liberation fonts-noto-cjk` (in addition to the native AVIF
prerequisite above). The engine recognizes both the `liberation` and
`liberation2` font directories. CI installs these packages before the tests.

Run the required checks before finishing any change:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
python3 tools/check_site_neutrality.py
cargo test --workspace
cargo test --release -p render-core --test test262 \
  pinned_test262_manifest_reports_a_real_baseline -- --ignored --exact --nocapture
```

`tools/check_site_neutrality.py` enforces the no-per-site-branches rule
mechanically, so a capability gap cannot be quietly closed by special-casing a
host. It runs in CI alongside the other checks. The full test262 suite is
release-only because generated RegExp property-escape files exceed the per-file
timeout in a debug build; `cargo test --workspace` runs its 10 runner self-tests
and skips the pinned measurement.

Conformance suites:

- `third_party/test262` (fetched by `tools/fetch-test262.sh`) drives the
  JavaScript conformance runner in `crates/render-core/tests/test262.rs`.
- WPT reftests (`crates/render-core/tests/wpt_reftests.rs`) run against a
  pinned WPT checkout fetched by `tools/wpt/fetch-wpt.ps1`, configured through
  `RENDER_WPT_*` environment variables.

## Repository Layout

```text
crates/render-dom         DOM tree, namespaces, revisions, mutation journal
crates/render-html        HTML5 tokenizer, tree builder, encoding sniffing
crates/render-css         Stylesheet parsing, selectors, cascade, computed values
crates/render-layout      CSS formatting structure and solver (block, inline,
                          flex, grid, table) producing immutable fragments
crates/render-js          JS lexer, parser, interpreter, Web API builtins
crates/render-core        Page session pipeline, image decode, display list,
                          CPU rasterization, interaction, navigation, event loop
crates/render-net         Bounded HTTP(S) transport (ureq + rustls)
crates/render-browser     Native desktop shell (winit + softbuffer)
example/                  Local HTML fixtures for manual testing
docs/                     Notes and compatibility analysis
tools/                    Pinned conformance-suite fetch scripts
third_party/              Fetched pinned test262 checkout
```

## Architecture

The engine crates are strictly layered: `render-dom` knows nothing about CSS,
`render-css` knows nothing about layout, and `render-layout` knows nothing about
painting. `render-core` is the only crate that composes them.

1. `render-net` fetches documents and subresources over bounded HTTP(S).
2. `render-html` parses HTML into a `render-dom` tree, in the SVG and MathML
   namespaces where the document uses foreign content.
3. `render-css` parses stylesheets, matches selectors, applies the cascade, and
   resolves computed values.
4. `render-js` executes supported JavaScript against the DOM and keeps timers,
   promises, and invalidation alive after load.
5. `render-layout` builds the CSS formatting structure and lays out block, inline,
   float, flex, grid, table, and positioned flows into immutable fragments.
6. `render-core` drives load → style → layout → paint, decodes images, and
   rasterizes the display list on the CPU.
7. `render-browser` presents that surface in a native window with tabs,
   navigation, and input handling.

Standards are the authority: WHATWG/CSS/ECMAScript specifications, WPT, and
test262 outrank intuition. There is no legacy implementation kept as reference;
the engine is the only implementation.

## Compatibility Strategy

Compatibility improves through narrow, test-backed slices:

- conformance runs against pinned test262 and WPT checkouts
- focused regression tests around real-world fixtures
- compatibility notes under `docs/`

Site-specific render adapters and external-browser fallbacks are intentionally
out of scope. Missing capability should be tracked as generic engine work, not
patched per site.

A capability that is absent is a TODO to implement, never something to delete,
stub out, or route around - and a document that describes a retired architecture
is a defect to rewrite, not to remove. See the "Priority -1" section of
[`docs/generic-browser-todo.md`](docs/generic-browser-todo.md).

## Security Model

- TLS certificate errors are fatal and are never retried with verification disabled.
- Desktop and headless `fetch` and XHR share CORS checks. Cross-origin requests can include cookies when credentials are enabled. A credentialed response requires an explicit matching origin and `Access-Control-Allow-Credentials: true`. Preflights omit cookies. A single safelisted byte range can avoid a preflight. Pages only see safelisted and exposed cross-origin response headers. Cookie-setting headers stay hidden. The transport follows redirects before the policy checks the recorded responses. Redirect preflights, origin tainting, preflight caching and `no-cors` remain incomplete.
- Pages cannot set the request headers the Fetch standard forbids, such as `Cookie`, `Origin` and `Host`.
- Persistent cookies and `localStorage` are stored in the profile directory (`RENDER_PROFILE_DIR`, or the platform data directory); the cookie file is readable only by its owner on Unix. `SameSite` is parsed and stored but not enforced yet.
- Remote pages cannot read `file:` URLs; local file access is enabled only for local documents and their resources.
- Network responses and data URIs have in-memory size limits.

This is still an experimental single-process browser engine, not a hardened sandbox for hostile web content.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for setup, review expectations, and change guidelines.

## License

rENDER is distributed under the **rENDER Non-Commercial License 1.0** in
[`LICENSE`](LICENSE).

The license permits personal, educational, research, experimental, hobbyist,
and other non-commercial use, including modification and non-commercial
redistribution. Commercial use requires a separate written license from the
copyright holder.

Third-party components, including material under `third_party/`, remain under
their respective licenses and are not relicensed by the rENDER license.
