# Browser-first graphics engine roadmap

rENDER already owns its CPU display-list, raster and retained compositing
pipeline. The wgpu presenter uploads composed CPU pixels; it is not yet a GPU
rasterizer. The target is a small browser-specific graphics engine that can
outperform general-purpose rendering on measured workloads, not feature parity
with every Skia API or an unmeasured claim of superiority.

## G0: Know the cost and preserve the reference

- Keep the deterministic scalar CPU rasterizer as the pixel reference. Measure
  display-list visits, tile/band/effect-cache hits and retained bytes, raster,
  composition, staging and logical upload bytes, GPU execution/present and
  input-to-visible latency. Track fallback reasons, cancellation and stale
  frames, as well as cold startup and peak process-tree/GPU memory.
- First milestone: correct partial GPU upload staging spans, including a
  nonzero x at the bottom of a frame, padded width 65, single-pixel and full
  transfers. Use checked arithmetic, preserve the row stride, compare all
  selected pixels and verify unchanged pixels outside damage via GPU readback.
  Record full/partial upload bytes and skipped/retried presentations. No speed
  claim without a native measurement. WebGPU's
  [linear texture data layout](https://gpuweb.github.io/gpuweb/#texel-copies)
  defines row stride separately from the last row's copied width.

## G1: Retain only useful work

- Build on the existing immutable PaintScene, 128px damage tiles, 512px scroll
  bands, affine/fixed/sticky layers, and bounded effect-surface caches. Bin
  commands in original order and cache only measured expensive, valid work.
  Include resource generations, font instance, DPR, color space, transform and
  viewport in keys. Keep byte-budgeted eviction, conservative clip/effect halos
  and atomic frame generation checks.
- Use safe disjoint slices, bounded workers and cancellation for provably
  independent tiles; preserve ordered blending and exact seams. Prefer
  compiler-vectorizable safe slice kernels over unsafe intrinsics. Retain the
  scalar reference and full-scene fallback.

## G2: Extract a lower-level library after improvements

- Introduce a device-space graphics command/resource-provider seam, then extract
  proven color, surface, coverage, blend, path and gradient kernels into a
  self-owned render-gfx crate if this removes dependencies or duplication.
  Layout, DOM, CSS and sticky/document semantics stay in render-core; lower
  commands before handing them to graphics. Do not depend on DOM or JS from
  the library. Canvas shares reference coverage today; preserve its state,
  readback and compositing semantics while sharing primitives.
- Preserve measure/draw agreement in the font backend. Add a byte-bounded
  glyph atlas keyed by exact font generation, glyph, scale and subpixel phase.
  Test mixed scripts, fallback, ligatures, emoji and bidi, plus path fill rules,
  antialiasing, dash/stroke, gradients, clips, filters and masks.

## G3: Direct GPU drawing, not CPU upload

- Implement offscreen/native wgpu drawing of ordered scissored rectangles,
  then premultiplied alpha, images, rounded clips, glyph masks and bounded
  layers. Retain GPU-resident tiles, transform/composite on the GPU, and upload
  changed geometry/resources rather than a complete CPU viewport. Verify device
  loss, zero size, resize, DPR, texture limits and low-memory fallback. Use
  CPU fallback at a safe layer boundary, or for the entire scene if needed.
- Add general paths and effects only when semantic/visual gates pass. Keep
  platform support and safe Rust; no new unsafe code. Test CPU and GPU output
  with identical command streams, alpha/color-space settings and clipping.

## G4: Reproducible acceptance

- For each optimization require pixel-exact comparison with the existing CPU
  reference where semantics are identical, including damage outside the changed
  region, plus selected rendering/WPT and full workspace/strict lint. For
  cross-library antialiasing differences, predeclare an error tolerance and
  compare against semantic reference tests; never hide unsupported commands.
- Pin hardware, OS, compiler/build and dimensions (including 1080p/4K and DPR
  1/2), fixed generated scenes and identical font/assets. Compare rENDER
  against pinned Skia CPU and GPU backends separately. Distinguish cold
  initialization/shader/font caches from warm draw, alternate order over at
  least six paired runs, synchronize GPU execution rather than measuring only
  queue submission. Report absolute p50/p95/p99 latency, CPU/wall, bytes, peak
  RSS/texture memory, binary size and raw samples. Reject regressions outside
  the previously declared workload/error budgets.
- Compare actual browser load, visible ready state, scrolling and interaction
  separately with identical local generated pages on the same machine.
  Headless-to-headless and native-to-native comparisons are distinct. Use
  controlled public network/cache tests for any real-site claim. Require the
  expected visible pixels and functional interaction before interpreting timing.
- Treat 10x-100x as a target for identified repeated work, not a guaranteed
  whole-browser speedup. Publish only measured results and limitations.
