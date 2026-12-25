# Native Skia CPU baseline — private, unexecuted build proposal

## Provenance and toolchain

One fixed upstream pin: official Skia **M156 c9cc135571abbad12862e6babe1aee05cc914c56**, source tree **fbb5a5dd0965d0c9b0fe73756bdc42c4c76c72ad** (2026-12-23 milestone update observed on canonical [Skia M156 Gitiles](https://skia.googlesource.com/skia/+/refs/heads/chrome/m156)). Verified source identities: [DEPS](https://skia.googlesource.com/skia/+/refs/heads/chrome/m156/DEPS) Git blob a3924b34b518970e832797e96d96ef5859c72fd6; [LICENSE](https://skia.googlesource.com/skia/+/refs/heads/chrome/m156/LICENSE) blob e32636d5668d51ca7a938ae6cef93c795c656d7c, BSD-3-Clause. Keep upstream and enabled dependency notices; do not distribute library binaries without corresponding notices. No native prebuilt Skia library or dependency download was verified or installed. The earlier cached M156 observation 964be382... was superseded by this newer canonical branch response; use the immutable c9cc... SHA, never fetch a moving branch during a measurement.

Use M156's official [Linux AMD64 Clang toolchain descriptor](https://skia.googlesource.com/skia/+/refs/heads/chrome/m156/toolchain/download_linux_amd64_toolchain.bzl), descriptor blob 09a493e6cef01082375d7328119e4b10d0ecb0ca: Clang 18.1.8 artifact SHA256 **8c31a2780d4dd802facac8f72308339b900f14c74dec84c2a5d89fb7bb607f16**. Its official mirror helper yields [the exact archive](https://cdn.skia.org/bazel/8c31a2780d4dd802facac8f72308339b900f14c74dec84c2a5d89fb7bb607f16.zip); require hash before extraction and verify compiler version. This is the M156 branch's pinned build compiler, not the moving main branch docs' newer recommended version. Use the same compiler and C++ standard library flags for Skia and the harness; record host sysroot, compiler/linker and enabled native dependencies. Do not silently fall back to GCC, which Skia's [build docs](https://skia.org/docs/user/build/) report can slow rasterization substantially.

M156 original [fetch-gn script](https://skia.googlesource.com/skia/+/refs/heads/chrome/m156/bin/fetch-gn), blob ebdc31c4496ab78830d23b4acf448a2e41b7c237, downloads GN revision b2afae122eeb6ce09c52d63f67dc53fc517dbdc8 from official CIPD; Ninja package in DEPS version 2@1.12.1.chromium.4, original [fetch-ninja script](https://skia.googlesource.com/skia/+/refs/heads/chrome/m156/bin/fetch-ninja) blob 4dbbf499c6a2a94d64b8e213bc65025daa99b8cc. Verified official CIPD package archive metadata instead of trusting a moving tag: [GN exact instance](https://chrome-infra-packages.appspot.com/p/gn/gn/linux-amd64/+/ajv8U9glvMrF5bS3vcwQzpOWoEpomsaE7DMIylx_PZwC) archive SHA256 6a3bfc53d825bccac5e5b4b7bdcc10ce9396a04a689ac684ec3308ca5c7f3d9c, [Ninja exact instance](https://chrome-infra-packages.appspot.com/p/infra/3pp/tools/ninja/linux-amd64/+/Px8cwPaaG8_fZ_tsK8dBmx3YEruNDnmvqb-oo1U7UIIC) archive SHA256 3f1f1cc0f69a1bcfdf67fb6c2bc7419b1dd812bb8d0e79afa9bfa8a3553b5082; the latter explicitly has the M156 version tag 2@1.12.1.chromium.4. Fetch these exact official instances and verify archive SHA before extraction; record obtained executable digests/versions too. Fail closed if source/DEPS/license/toolchain identities differ.

## Bounded official-only checkout/build

This is deliberately a validation-only build plan, not a default project dependency or a published job. Standard GitHub Ubuntu 24.04 runner, one job, max 45 minutes, 2 build jobs, read-only checkout permissions, no secrets, no paid larger runner, no artifact containing private captures. Use a fresh RUNNER_TEMP directory. Proposed source checkout:

- Git init + shallow git fetch --depth=1 https://skia.googlesource.com/skia.git c9cc135571abbad12862e6babe1aee05cc914c56, detached exact commit; verify git rev-parse HEAD^{tree}, git hash-object DEPS, git hash-object LICENSE.
- Shallow-checkout only explicit public dependency revisions needed by the raster-only build, each directly from the pinned M156 DEPS:
  - buildtools: https://chromium.googlesource.com/chromium/src/buildtools.git at 729495f2ffa69080907780591fa2a630b2556e98.
  - partition_alloc: https://chromium.googlesource.com/chromium/src/base/allocator/partition_allocator.git at 03cc513177b4340bee3dbfd46f6dd5fdded43b79.
  - highway: https://chromium.googlesource.com/external/github.com/google/highway.git at 457c891775a7397bdb0376bb1031e6e027af1c48.
- This minimal dependency hypothesis is **not yet built**; if a documented required dependency is missing, stop and review the exact official DEPS entry, do not silently pull a different source or automatically install everything. tools/git-sync-deps official full shallow sync is an alternative after review if disk/network budget permits; no Emscripten activation.
- Verify the original bin/fetch-gn and bin/fetch-ninja source pins, then fetch their exact official CIPD instance archives with independently verified expected SHA256, not a mutable tag. Download the official Clang artifact, verify exact SHA256, extract in a disposable directory. Verify Clang/Clang++ executables and C++20 availability; do not silently change versions.
- Append only a local executable target to the disposable official Skia BUILD.gn (original blob 2c371506cc7ddb87d5a9151802d0e80fa3fe30ef); copy the independent skia_cpu_baseline.cc there. No changes to Skia renderer code.

    skia_executable("render_cpu_baseline") {
      sources = [ "skia_cpu_baseline.cc" ]
      deps = [ ":skia" ]
    }

Suggested GN args (verified names in M156 [gn/skia.gni](https://skia.googlesource.com/skia/+/refs/heads/chrome/m156/gn/skia.gni), blob 7d729120d0fab2606e7340f3ebb861811f077a12). No SIMD disable, no optimize-for-size, no substitute/custom alpha blend. Keep PartitionAlloc enabled (official default on standalone Clang); no image codecs/fonts needed by solid rect fixture.

    is_official_build=true is_component_build=false is_debug=false
    cc="<verified clang>" cxx="<verified clang++>"
    target_cpu="x64"
    skia_enable_ganesh=false skia_enable_graphite=false
    skia_enable_pdf=false skia_enable_svg=false skia_enable_skottie=false
    skia_enable_tools=false skia_enable_precompile=false
    skia_enable_fontmgr_empty=true
    skia_use_freetype=false skia_use_fontconfig=false skia_use_harfbuzz=false
    skia_use_icu=false skia_use_expat=false skia_use_zlib=false
    skia_use_libjpeg_turbo_decode=false skia_use_libjpeg_turbo_encode=false
    skia_use_libpng_decode=false skia_use_libpng_encode=false
    skia_use_libwebp_decode=false skia_use_libwebp_encode=false
    skia_use_wuffs=false skia_use_piex=false skia_use_perfetto=false
    skia_use_x11=false skia_use_gl=false skia_use_vulkan=false
    skia_use_partition_alloc=true

- bin/gn gen out/render_cpu --args=...; official fetched Ninja third_party/ninja/ninja -j2 -C out/render_cpu render_cpu_baseline. Use official GN target linkage rather than manually guessing Skia archive dependencies. Verify all package/compile/link manifests before benchmarking; record args.gn, exact source/DEPS/tool hashes, system/compiler versions and executable SHA256. Fail explicitly if toolchain/sysroot flags or dependency allowlist cannot build; no unreviewed fallback. No automatic deployment.

## Exact fixture and measurement contract

The ignored Rust test exports the **same** current rENDER synthetic fixture() commands (A/B, sparse/overlap, 640×360/1280×720), not duplicated geometry. It also generates an opaque-only version by setting source alpha to 255 while retaining all command order and geometry. Eight pairs = 16 ordered text manifests + independent render-core full RGBA8 CPU reference files, no captured or authenticated data. Export-only mode generates the immutable 16 manifests and exact 16 references once. Per-fixture measurement mode generates the same two manifests/references in a fresh directory, measures actual full and existing retained owned-output CPU rendering in an optimized test binary, and independently compares complete CPU pixels every sample. The driver verifies each regenerated A/B manifest/reference hashes against the immutable originals.

The native Skia C++ harness consumes exactly those manifests, calls SkSurfaces::WrapPixels explicit RGBA8888 premultiplied, opaque white background, no color-space conversion (same encoded bytes), AA/dither disabled, fill rectangles, native SrcOver paint order. Three paths:
- Full allocate/wrap/white clear/ordered draw.
- Retained **owned output**: copy existing bytes into fresh native surface, derive exact dirty union, clip and clear white with Src, replay current intersecting commands. Comparable output ownership to render-core's retained path.
- Retained **in-place**: same dirty union/replay over existing resident CPU buffer; separately labeled, not compared as equivalent to owned copy.

No PNG/image snapshot/IO/readback in timing, CPU surface memory directly accessible. Compare Skia dirty to its *own* full native pixel output every sample. Compare independent rENDER reference RGBA8 to Skia full A/B outside timing, report differing pixels/channels, max absolute channel error, aggregate error, exact/nonexact. All alpha output must remain opaque. Opaque subset must be exact or job fails. Alpha native Skia may round premultiplied colors differently; never alter the library's native blending to force agreement, nor label differing pixel output as exact equivalent. No GPU timing, Skia GPU comparison, Chrome or full browser claim.

Build the optimized Rust test executable and pinned native Skia CPU executable once each on the same standard runner; generate initial references once before timing. The private Python driver then performs two paired fixture blocks per each of the eight fixtures: Rust then Skia and Skia then Rust, alternating order parity across fixture index. Both binaries execute 3 warmups + 21 A/B samples for every path in each block; each block is a fresh process, process startup, executable build, fixture I/O and pixel checks excluded from timing. This is interleaved at fixture-block granularity, not per individual sample. Preserve both block orders and raw timings separately to expose heat/cache/time effects. CPU full owned memory and retained owned copy output boundaries are comparable; Skia retained in-place remains separately labeled. The driver enforces identical fixture bytes, exact native full-vs-dirty each sample, all 32 independent pixel comparison reports (16 opaque exact A/B), 48 native summaries and 1008 raw samples, 32 rENDER CPU summaries/672 samples, 16 paired blocks/32 invocations. No arbitrary success-speed threshold, no exact-equivalent alpha speed ratio if output differs, no native/Skia comparison across different hosts. The job is hard-capped at 45 minutes; Rust initial compile 8min, native build 26min, cross-driver 4min plus bounded setup/checks. Runtime not measured yet; timeout is a reported blocker, never hidden. Archive only synthetic reproducibility logs and hashes with required licenses, not dependency binaries. This source/build proposal has not been compiled or published.
