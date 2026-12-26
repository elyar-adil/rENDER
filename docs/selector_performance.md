# DOM query and scroll measurements

These local Windows measurements compare rENDER revision `05ae1e1` with
`117272e`. Chrome 159.0.8154.113 ran the same DOM workload. The scroll
measurements cover rENDER's CPU rasterizer only.

## Reproduce the DOM queries

Build each revision separately and keep a copy of the earlier executable.
Run from the newer checkout with paths to both executables and Chrome.

```powershell
cargo build --locked --release -p render-browser --bin render-headless --bin render-perf
python tools/selector_benchmark.py --binary target/release/render-headless.exe --baseline target/baseline-headless.exe --chrome 'C:\Program Files\Google\Chrome\Application\chrome.exe' --rows 1000 --rounds 5 --repeats 100
```

The same local HTML contains a hidden list of 1,000 items. Each sample
uses three warmups followed by 5,000 first-match queries or 100 edge
queries. The timer covers the JavaScript loop, DOM calls and result
checks. It excludes browser startup, layout and painting. The tool
alternates engine order and reports every sample.

| Median microseconds per call | Earlier rENDER | Updated rENDER | Chrome |
| --- | ---: | ---: | ---: |
| `querySelector('.card')` | 30.388 | 1.428 | 0.160 |
| `querySelectorAll('li:first-child,li:last-child')` | 6190.509 | 32.310 | 36.000 |

All engines returned the expected timed query counts. Separate checks cover
element scope, tree order, closest ancestors, and detached elements.
The earlier version passed two of six checks. The updated version and
Chrome passed all six. A small difference on one list query cannot establish
an overall browser ranking. First-match calls still cost about nine times
as much as in Chrome.

## Reproduce CPU scrolling

```powershell
target/release/render-perf.exe --fixture all --iterations 5 --warmup 1 --scroll-steps 6
```

Run four pairs, alternating which release executable goes first, after
other builds have finished. Compare the median of each run's
`scroll_render.median` and `scroll_render.p95`, converted to milliseconds.
The four fixtures retained identical output counts and surface dimensions.

| Fixture | Earlier median | Updated median | Earlier p95 | Updated p95 |
| --- | ---: | ---: | ---: | ---: |
| generated | 12.651 | 5.812 | 16.323 | 9.179 |
| index | 1.446 | 1.407 | 1.912 | 1.787 |
| hn | 3.591 | 3.279 | 4.073 | 3.934 |
| portal | 5.738 | 5.453 | 8.850 | 8.718 |

The generated page contains 768 cards. Clipping to the surface before
visiting the glyph mask saves the most work when many glyphs are offscreen.
Smaller changes may reflect timing noise. These timings exclude network,
JavaScript, input dispatch and window presentation. For a deterministic
pixel check, run the clipping regression independently.

```powershell
cargo test --locked -p render-core --lib glyph_mask_cropping_preserves_bearings_stride_and_coverage
```
