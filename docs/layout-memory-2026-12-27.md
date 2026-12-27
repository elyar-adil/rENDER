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
| rENDER d961772 | 876.29, 875.55, 875.77 | 875.77 |
| rENDER 420cb81 | 42.18, 45.42, 47.97 | 45.42 |
| Edge 159.0.4402.78 | 406.45, 441.29, 391.45 | 406.45 |

The headless rENDER process ran alone. Edge had 16 to 19 processes at its
sampled peaks. These products have different isolation and platform costs.
The results apply to this allocation pattern only. No overall browser ranking
or attribution of a particular user's memory use follows from this test.

## Layout checks

At WPT revision c7fdee80f3f17b4e9813964916afdfd57ace863f the same
848 system-font pairs moved from 58 matches to 64, with 32 mismatches and
752 unsupported pairs. Comparing by test path found exactly six differences,
all from failing to passing. A separate strict run of flex-aspect-ratio
025, 026 and 045 through 054 matched all 12 references. The larger
selection remains red.
