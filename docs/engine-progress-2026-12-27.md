# rENDER engine measurements, 2026-12-27

This Windows x64 preview still fails the practical playback and article
navigation goals. The long-term targets are full WPT and Test262 conformance,
lower latency than Chrome and WebKit on equivalent work, and a substantially
smaller distribution. A passing regression gate only establishes its own
coverage. Keep unsupported cases in the denominator.

## Public pages

The runs used separate empty profiles, the normal network path and no account.
Live pages, network responses, cache state and machine load vary. These are
observations from individual runs. They do not measure sustained frame rates.

* Opening either Zhihu origin redirected to the sign-in page. The desktop
  browser painted the Chinese form. A syntax highlighting library's repeated
  graph traversals hit the default 50 million step script limit. A diagnostic
  run with a larger limit took over 44 seconds. The shipping limit remains
  unchanged. Login and subsequent article navigation are unverified.
* The Bilibili homepage still reported loading at a 13 second headless budget.
  On video page `BV1FSS3zVEUb`, one player script turn took 50.416 seconds
  before the iterator changes. Later observations on the same script ranged
  from 0.331 to 0.590 seconds. The original 18 second navigation budget took
  71.506 seconds and remained in loading. A later run took 18.604 seconds,
  reached document complete and still exceeded the settle budget. On the
  packaged build the same turn took 0.392 seconds. Navigation settled in
  17.611 seconds with 55 images and 44 page fetches. Those counters cannot
  prove playback.
* Desktop instrumentation saw a player object after the MP4 capability check.
  A typed array species constructor previously failed a receiver check.
  After fixing construction, the page still logged a state initialization
  error involving `attachExtState`. The player area remained black, with no
  advancing video observed during a 35 second desktop run. The page's
  internal exception handlers can leave
  the browser's uncaught script error count at zero.

## Standards

| Corpus | Observed outcome |
| --- | --- |
| HTML tree construction, pinned html5lib and WPT | 7,196 of 7,377 matched, 140 classified differences, 41 known defects. The tokenizer changes preserved the report byte for byte. |
| Test262 at `5ef1e5723be95296f36afb0386676fed0205869c` | 53,869 files, 103,199 variants. 91,781 passed, 11,115 failed, 294 skipped, 7 unsupported, 2 timed out, zero crashes. All 264 baseline buckets passed their regression gates. |
| WPT at `c7fdee80f3f17b4e9813964916afdfd57ace863f` | 848 system-font match pairs from css-logical, css-sizing, css-box and css-display. Before changes 46 passed, 50 failed and 752 were unsupported. After changes 52 passed, 44 failed and 752 were unsupported. No skips, crashes or infrastructure errors. |

The Test262 full run included the new iterator path and preceded the later
base64, audio and constructor work. After the construction fixes the following
six Test262 path prefixes passed all 372 variants, up from 356 in a paired
scoped run. Set `RENDER_TEST262_PATH_PREFIX` to one path at a time to repeat.

| Path | Passed / total |
| --- | ---: |
| `built-ins/TypedArray/prototype/subarray` | 134 / 134 |
| `built-ins/Reflect/construct` | 20 / 20 |
| `language/expressions/new.target` | 28 / 28 |
| `built-ins/TypedArray/from` | 42 / 42 |
| `built-ins/Promise/resolve` | 60 / 60 |
| `built-ins/RegExp/prototype/Symbol.split` | 88 / 88 |

The WPT selection still fails the overall
check. The six newly matching tests are `block-size-with-min-or-max-content-2`
through `-7`. A separate strict run confirmed all six pixel comparisons.
Vertical writing, cyclic percentages and other intrinsic sizing cases remain.

To reproduce the WPT selection, use `tools/wpt/discover-reftests.py` with
`--root`, `--area css/<directory>` and a distinct `--output` per directory.
Concatenate the four TSV files. Set `RENDER_WPT_ROOT` and `RENDER_WPT_MANIFEST`
to the checkout and the combined file. Use a fresh `RENDER_TEST262_RUN_DIR`
for a new Test262 run with the pinned checkout installed.

```sh
cargo test --locked -p render-browser --test wpt_reftests -- --ignored --exact official_wpt_reftests --nocapture
cargo test --locked --release -p render-core --test test262 pinned_test262_manifest_reports_a_real_baseline -- --ignored --exact --nocapture
```

## Performance

Four alternating pairs of local release builds ran all four fixtures at
1280 × 720, one warmup, six measured iterations and six scrolls per iteration.
Values below are medians across runs of each reported statistic in ms.
The baseline predates this round of engine work. The candidate uses the
release build at `02ccd06`. This benchmark
excludes scripts, networking and window presentation.

| Fixture | First visible median, before → after | First visible p95, before → after | Scroll median, before → after |
| --- | ---: | ---: | ---: |
| generated | 109.180 → 72.942 | 113.556 → 81.294 | 5.580 → 5.568 |
| index | 3.590 → 3.286 | 3.816 → 4.008 | 1.398 → 1.397 |
| hn | 24.882 → 19.817 | 26.196 → 22.119 | 3.097 → 3.265 |
| portal | 75.158 → 59.137 | 81.183 → 64.160 | 5.159 → 3.447 |

The portal display list shrank from 396 to 388 items. Separate headless
RGB comparisons of index, hn and portal had zero differing pixels after
stripping scripts and external resource references and fixing animation time.
The small samples make p95 sensitive to individual outliers.

A local selector comparison used Chrome 159, five rounds, 1,000
rows, 100 repeated edge-list queries and 5,000 first-match queries per round.
The candidate measured 1.396 µs per cached edge-list query versus 32.903 µs
on the baseline and 43.000 µs in Chrome. First-match times were 1.445 µs,
1.470 µs and 0.220 µs respectively. These queries cover a stable DOM and
favor repeated reads. They provide no whole-browser ranking.

```sh
python tools/compare_render_perf.py --baseline OLD_PERF --candidate NEW_PERF > pairs.json
python tools/selector_benchmark.py --binary NEW_HEADLESS --baseline OLD_HEADLESS --chrome CHROME --rows 1000 --rounds 5 --repeats 100
```

## Regression checks

Formatting and strict workspace Clippy passed. The site-neutrality check
reported 0 blocking and 32 advisory findings. The final workspace run had
3,922 passes, 19 ignored tests and one timing failure in
`actual_fractional_worker_matrix_matches_full_raw_reference`. That test
compares two paths in the same build. It preserved exact pixels in all 144
cases in each run. The integer band median gate was unstable under its
original threshold. The 72 control samples gave these timings.

| Run | Direct median | Worker median | Direct p95 | Worker p95 | Result |
| --- | ---: | ---: | ---: | ---: | --- |
| Workspace with three test threads | 8.583 ms | 8.994 ms | 46.870 ms | 48.949 ms | Failed |
| Isolated browser package build | 6.736 ms | 7.376 ms | 37.758 ms | 38.722 ms | Failed |
| Original workspace test executable in isolation | 7.828 ms | 6.547 ms | 40.725 ms | 38.225 ms | Passed |

## Implementation boundaries

* HTML scanning borrows contiguous text. Cascade reuse checks the parent and
  full cascade inputs. Display list construction skips redundant ancestor
  walks and duplicate effects. Font metrics and masks have bounded caches.
* JS iteration shares snapshots and advances strings by UTF-16 code point.
  Map and Set use indexed lookups. Repeated tree-only selector queries
  reuse bounded results scoped to the root and DOM revision. Returned lists
  remain independent. Construction now scopes the new target across built-in
  species calls, inheritance, exceptions and reflected construction.
* Desktop compilation moves large external script batches to a bounded
  worker. The page still executes scripts in order. Microtask draining can
  yield between batches while preserving checkpoints. A single synchronous
  callback can still monopolize the UI thread. Headless fetches overlap
  with a maximum of six and preserve cookie ordering across completions.
* Native interaction includes a three-dot menu, keyboard navigation, context
  copy, improved window controls and link targeting. A user gesture can
  open one HTTP(S) tab through `window.open`. It returns null. Named window
  reuse and a full WindowProxy are missing.
* Progressive MP4 supports H.264 video with bounded mono or stereo AAC-LC
  decoding through Symphonia and desktop output through CPAL on Windows
  and macOS. The regression fixture contains a green frame sequence and a
  synthetic 437 Hz signal. Tests check PCM, seeking, gain, mute, pause and
  resampling. Physical sound output and macOS remain unverified. Linux and
  headless runs have no audio sink. Separate MSE audio and video tracks,
  adaptive streaming and WebAssembly remain open.

## Windows package

The release at `02ccd06` contains a 26,393,088 byte desktop executable and
a 554,496 byte dav1d DLL, together 25.70 MiB. The 18.48 MiB ZIP also includes
the headless executable and license notices. Extracted native and headless
binaries rendered the expected green pixels in the packaging smoke test.
These numbers exclude platform libraries. A comparison against another
browser needs equivalent functionality and identical accounting for shared
libraries and resources.

## Desktop and standards follow-up at da69941

The Windows desktop executable uses the GUI subsystem. The headless and
performance tools keep their console entry points. The package check reads
the PE subsystem field for both distributed executables. The menu and
Ctrl+Shift+T reopen up to 16 recently closed destinations in their original
tab positions, limited to the current window. This keeps URLs in memory and
omits inline data and URLs with embedded credentials. It does not preserve a
page heap, form contents or a POST body. The macOS shortcut is unverified.

Desktop and headless requests share CORS handling for credentials,
preflights, byte ranges and exposed headers. A local two-origin integration
test covers a permitted preflight, a denied one and a safelisted range.
Redirect checks happen on recorded responses after transport follows the
chain. Redirect preflights and origin tainting remain open.

The following Test262 runs used the revision above. The comparison matches
individual paths and variants from the earlier full run. The two typed array
directories gained 116 passes together, including fixes already measured in
the smaller construction runs. The results overlap and cannot be added to
the published full-suite count.

| Path prefix | Earlier passes | Follow-up passes | Total |
| --- | ---: | ---: | ---: |
| `built-ins/TypedArray` | 2,810 | 2,876 | 2,876 |
| `built-ins/TypedArrayConstructors` | 1,396 | 1,446 | 1,446 |
| `built-ins/String` | 2,397 | 2,397 | 2,443 |

The typed array changes cover custom iterators, array-like conversion order,
buffer resizing, detachment and inherited indices. Searches can read a view
without allocating a copy of its contents. The String run had the same 46
failing variants, including the missing normalize method.

On the same 848 WPT system-font pairs, horizontal grid margin trimming
increased matches from 52 to 58 and reduced failures from 44 to 38. The
other 752 pairs remain unsupported. All seven focused grid margin-trim
pairs matched. The full selection still fails. Block and flex margin
trimming remain open.

Formatting, strict workspace Clippy and 15 packaging tests passed. Site
neutrality recorded zero blocking and 32 advisory findings. The three-thread
workspace run recorded 3,937 passes, 19 ignored tests and one failure in the
integer timing gate. Direct and worker medians were 9.511 and 9.899 ms.
Re-running the same executable with only the scroll test enabled passed
with medians of 10.649 and 10.076 ms and p95 of 52.706 and 52.267 ms.
Both runs matched the full raster reference in all 144 samples. The
thresholds are unchanged. Timing stability remains unresolved.

The Windows x64 ZIP measured 19,397,697 bytes. The desktop executable
measured 26,406,912 bytes and dav1d.dll measured 554,496 bytes. Extracted
native and headless screenshot checks passed. Launching the extracted
desktop binary with no arguments produced one application window and
Winit's internal tool window, with no console window.

Two fresh-profile desktop runs included a diagnostic script that sampled
document readiness and the first video element. Opening zhihu.com reached
the sign-in form. The 26 second screenshot delay took 40.28 seconds from
launch to exit. Article navigation remains unverified. On the same video
page as above, a 35 second screenshot delay took 37.31 seconds. The last
four samples reported a complete document with no video element. The
player region remained black. These times include deliberate waiting
and do not measure page load time.
