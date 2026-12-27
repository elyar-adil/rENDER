# Windows layout and memory checks, 2026-12-27

## What changed

* CSS now applies vertical alignment to the actual inline box. A blockified
  flex or grid item no longer shifts anonymous text as if it were a second
  aligned inline. The middle alignment uses the parent's baseline minus
  half the x-height in downward device coordinates.
* Generated boxes use their own float and clear properties. Clearance on a
  zero-height clearing box separates the enclosing block's margins. An
  independent formatting context includes enclosed floats in its auto height.
* Flex sizing transfers aspect ratios and min/max constraints between axes.
  Single-line column containers use the widest item for the cross-axis
  intrinsic contribution. A local Chrome check of the centering regression
  measured a 2,000 px panel at x = -600 inside an 800 px column.
* When the viewport seed is current, the root font size is unchanged and no
  computed style establishes a size container, the renderer can omit the
  extra layout used to measure containers. Real size containers retain the
  bounded feedback loop.
* Script allocations reuse swept slots with a fresh generation and check
  generation on access. Dead functions release their captured environments
  and coroutine cache entries. Closures share immutable parsed bodies while
  retaining independent bindings. Collection thresholds follow the live set.
  The arena keeps its high-water capacity. Auxiliary promise and regular
  expression records still need lifetime management.
* For installed faces with at least 12,000 glyphs, the native text backend
  keeps the source bytes, advances and character map. It requests individual
  outlines from ttf-parser and fills them through the engine's existing
  nonzero path rasterizer. The threshold is an implementation choice.
  Antialiasing can differ from fontdue. Smaller faces and downloaded fonts
  retain their compiled fontdue path.

## Reproducible memory workload

The local fixture creates 300,000 short-lived closures over separate objects.
The script checks the final checksum of 45,000,150,000 for every process.
Each run starts a fresh headless browser and profile on Windows x64. The
sampler sums private bytes across the launched process tree, waits 20 ms
between samples and alternates run order. Brief peaks can be missed.

~~~powershell
python tools/benchmark_closure_memory.py --baseline OLD_HEADLESS --candidate NEW_HEADLESS --edge EDGE_EXE --rounds 300000 --runs 3
~~~

The tool requires Python 3.10+ and psutil. It includes process startup.
The local fixture has no network resources. The following measurements
compare the JS change before the later large-font work.

| Build | Peak private MiB, three runs | Median MiB |
| --- | --- | ---: |
| rENDER d961772 | 872.89, 876.89, 873.37 | 873.37 |
| rENDER current | 37.70, 40.07, 47.44 | 40.07 |
| Edge 159.0.4402.78 | 374.92, 363.64, 353.04 | 363.64 |

The headless rENDER process ran alone. Edge had 16 to 19 processes at its
sampled peaks. These products have different isolation and platform costs.
The results apply to this allocation pattern only. No overall browser ranking
or attribution of a particular user's memory use follows from this test.

## Layout checks

At WPT revision c7fdee80f3f17b4e9813964916afdfd57ace863f the same
848 system-font pairs now produce 72 exact matches, 24 mismatches and
752 unsupported pairs. The 72-case strict subset passes without a lost
match. Eight margin-trim and flex sizing cases moved from failing to passing
after the layout update. The broader selection remains incomplete.

The fixed offline fixture in `tools/benchmark_style_pass.py` contains 400
rows and 2,000 boxes. The current candidate preserved the baseline RGBA
hash, geometry and display-item count while reducing median cascade matching
from 26.188 ms to 16.689 ms, layout from 74.163 ms to 64.715 ms and process
time from 222.717 ms to 178.847 ms over seven alternating runs. The test is
local and deterministic. It is not a whole-site ranking.

The Chrome comparison fixture uses 1,180 by 684 CSS pixels at DPR 1. Float
and flex rectangles were identical. Its full-page color difference was
29,423 pixels at the configured threshold, with 4,693 pixels remaining after
removing text. CJK widths matched in the calibration row. Latin and digit
metrics remain narrower than Chrome. These are known renderer differences.

Fresh public-page checks measured peak private memory of 1,252 MiB for
`www.qq.com` and 1,177 MiB for `www.163.com` under this machine's network
conditions. The first non-empty frames arrived at about 1.25 s and 0.81 s.
Some page scripts still blocked the window for more than 1.5 s. The QQ main
bundle executed about 25.9 million interpreter steps and raised a script
exception, so this is not a claim of production-site parity.
