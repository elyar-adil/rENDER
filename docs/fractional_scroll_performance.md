# Fractional high-DPI scrolling

Trackpads can produce a fractional physical-pixel scroll offset even on a display
with an integer device-pixel ratio. Previously this sent otherwise simple
vertical retained layers through the generic affine sampler, which checked
and interpolated four neighbors for every destination pixel. The existing
integer-translation blit could not help.

With no source/reference clip, an integer horizontal translation, and a
translation-only transform, fractional vertical scrolling now composites rows
with exact source bounds and two vertical samples. Equal neighboring colors
need no interpolation. Other affine and clipped transforms still use the
general path. Scroll coordinates, opacity, alpha interpolation, clipping and
cancellation are preserved.

## Reproduce

```bash
cargo build --release -p render-browser --bin render-headless
python3 tools/benchmark_fractional_scroll.py target/release/render-headless
# Or compare two preserved release binaries on the same machine:
python3 tools/benchmark_fractional_scroll.py /path/to/before /path/to/after
```

The benchmark navigates the actual browser's headless entry point to a
self-contained long-form HTML fixture with 160 text cards, sticky and fixed
content, and no network requests. The browser's retained-compositor scroll
diagnostic measures 32 repeated 16 CSS-pixel scroll increments at 1180 × 780
CSS pixels. DPR 2 exercises integer-pixel scrolling; DPR 2.015625 generates
32.25 physical-pixel increments, reproducing the fractional-offset path
encountered with trackpad input at high DPI.

## Recorded comparison (Linux cloud CPU, release builds)

Three alternating runs against master `1c484699`, before and after the
vertical-row fast path:

| Scroll test | Before | After |
|---|---:|---:|
| Fractional median, median of three runs | 234.942 ms | 19.924 ms |
| Fractional p95, median of three runs | 364.951 ms | 70.655 ms |
| Integer median, median of three runs | 8.319 ms | 5.834 ms |

Fractional median decreased 91.5%; p95 decreased 80.6%. The screenshot and
retained-scroll output at CSS offsets 0, 200 and 600 were byte-identical PNGs
between the two release binaries. The raster unit test separately compares
full pixel arrays against the generic sampling path, covering negative and
positive offsets, clipping, alpha, equal neighboring colors and cancellation.

These numbers measure the shared retained compositing pipeline, not macOS
native-window event-to-present latency. Cold-band rasterization and platform
presentation are still potential bottlenecks; no end-to-end frame-rate claim is
made. Existing fractional retained-versus-full-raster visual differences are
unchanged by this optimization.
