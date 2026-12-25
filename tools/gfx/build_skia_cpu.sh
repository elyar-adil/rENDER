#!/usr/bin/env bash
# Proposal only: execute solely in the specifically reviewed disposable job.
set -euo pipefail
test "${RENDER_SKIA_REVIEWED_RUN:-}" = 1
test -n "${RUNNER_TEMP:-}"
test "$#" = 2
HARNESS=$(realpath "$1")
RECORD=$(realpath -m "$2")
test -f "$HARNESS"
test ! -e "$RECORD"
case "$RECORD" in "$RUNNER_TEMP"/*) ;; *) echo "binary record must be disposable" >&2; exit 1 ;; esac
WORK=$(mktemp -d "$RUNNER_TEMP/render-skia-cpu.XXXXXXXX")
SKIA="$WORK/skia"
PIN=c9cc135571abbad12862e6babe1aee05cc914c56
CLANG_SHA=8c31a2780d4dd802facac8f72308339b900f14c74dec84c2a5d89fb7bb607f16
fetch_pin() {
    local url="$1" sha="$2" dir="$3"
    mkdir -p "$dir"
    git -C "$dir" init --quiet
    timeout 300 git -C "$dir" -c protocol.file.allow=never fetch --no-tags --depth=1 "$url" "$sha"
    git -C "$dir" checkout --quiet --detach FETCH_HEAD
    test "$(git -C "$dir" rev-parse HEAD)" = "$sha"
}
fetch_pin https://skia.googlesource.com/skia.git "$PIN" "$SKIA"
cd "$SKIA"
test "$(git rev-parse HEAD^{tree})" = fbb5a5dd0965d0c9b0fe73756bdc42c4c76c72ad
test "$(git hash-object DEPS)" = a3924b34b518970e832797e96d96ef5859c72fd6
test "$(git hash-object LICENSE)" = e32636d5668d51ca7a938ae6cef93c795c656d7c
test "$(git hash-object BUILD.gn)" = 2c371506cc7ddb87d5a9151802d0e80fa3fe30ef
test "$(git hash-object gn/skia.gni)" = 7d729120d0fab2606e7340f3ebb861811f077a12
test "$(git hash-object bin/fetch-gn)" = ebdc31c4496ab78830d23b4acf448a2e41b7c237
test "$(git hash-object bin/fetch-ninja)" = 4dbbf499c6a2a94d64b8e213bc65025daa99b8cc
test "$(git hash-object toolchain/download_linux_amd64_toolchain.bzl)" = 09a493e6cef01082375d7328119e4b10d0ecb0ca
fetch_pin https://chromium.googlesource.com/chromium/src/buildtools.git 729495f2ffa69080907780591fa2a630b2556e98 "$SKIA/buildtools"
fetch_pin https://chromium.googlesource.com/chromium/src/base/allocator/partition_allocator.git 03cc513177b4340bee3dbfd46f6dd5fdded43b79 "$SKIA/third_party/externals/partition_alloc"
fetch_pin https://chromium.googlesource.com/external/github.com/google/highway.git 457c891775a7397bdb0376bb1031e6e027af1c48 "$SKIA/third_party/externals/highway"
# Official M156 fetch-script pins resolve to these exact public package
# instances; verify archive SHA256 before extracting either executable.
GN_INSTANCE=ajv8U9glvMrF5bS3vcwQzpOWoEpomsaE7DMIylx_PZwC
GN_SHA=6a3bfc53d825bccac5e5b4b7bdcc10ce9396a04a689ac684ec3308ca5c7f3d9c
NINJA_INSTANCE=Px8cwPaaG8_fZ_tsK8dBmx3YEruNDnmvqb-oo1U7UIIC
NINJA_SHA=3f1f1cc0f69a1bcfdf67fb6c2bc7419b1dd812bb8d0e79afa9bfa8a3553b5082
curl -fL --proto '=https' --max-time 120 --max-filesize 100000000 \
  "https://chrome-infra-packages.appspot.com/dl/gn/gn/linux-amd64/+/$GN_INSTANCE" -o "$WORK/gn.zip"
curl -fL --proto '=https' --max-time 120 --max-filesize 100000000 \
  "https://chrome-infra-packages.appspot.com/dl/infra/3pp/tools/ninja/linux-amd64/+/$NINJA_INSTANCE" -o "$WORK/ninja.zip"
printf '%s  %s\n' "$GN_SHA" "$WORK/gn.zip" | sha256sum -c -
printf '%s  %s\n' "$NINJA_SHA" "$WORK/ninja.zip" | sha256sum -c -
mkdir -p third_party/ninja
unzip -q "$WORK/gn.zip" gn -d bin
unzip -q "$WORK/ninja.zip" ninja -d third_party/ninja
chmod +x bin/gn third_party/ninja/ninja
sha256sum bin/gn third_party/ninja/ninja
bin/gn --version
third_party/ninja/ninja --version
# Official Skia compiler archive, referenced by the verified source descriptor.
curl -fL --proto '=https' --max-time 300 --max-filesize 2147483648   "https://cdn.skia.org/bazel/$CLANG_SHA.zip" -o "$WORK/clang.zip"
printf '%s  %s\n' "$CLANG_SHA" "$WORK/clang.zip" | sha256sum -c -
mkdir -p "$WORK/clang"
unzip -q "$WORK/clang.zip" -d "$WORK/clang"
test -x "$WORK/clang/bin/clang"
test -x "$WORK/clang/bin/clang++"
"$WORK/clang/bin/clang++" --version | tee "$WORK/clang-version.txt"
grep -F '18.1.8' "$WORK/clang-version.txt"
# Only add a standalone comparison client to the disposable upstream checkout;
# no modification of the library source, no custom Skia blend modes.
cp "$HARNESS" skia_cpu_baseline.cc
cat >> BUILD.gn <<'GN'

skia_executable("render_cpu_baseline") {
  sources = [ "skia_cpu_baseline.cc" ]
  deps = [ ":skia" ]
}
GN
mkdir -p out/render_cpu
cat > out/render_cpu/args.gn <<GN
is_official_build = true
is_component_build = false
is_debug = false
target_cpu = "x64"
cc = "$WORK/clang/bin/clang"
cxx = "$WORK/clang/bin/clang++"
skia_enable_ganesh = false
skia_enable_graphite = false
skia_enable_pdf = false
skia_enable_svg = false
skia_enable_skottie = false
skia_enable_tools = false
skia_enable_precompile = false
skia_enable_fontmgr_empty = true
skia_use_freetype = false
skia_use_fontconfig = false
skia_use_harfbuzz = false
skia_use_icu = false
skia_use_expat = false
skia_use_zlib = false
skia_use_libjpeg_turbo_decode = false
skia_use_libjpeg_turbo_encode = false
skia_use_no_jpeg_encode = true
skia_use_libpng_decode = false
skia_use_libpng_encode = false
skia_use_no_png_encode = true
skia_use_libwebp_decode = false
skia_use_libwebp_encode = false
skia_use_no_webp_encode = true
skia_use_wuffs = false
skia_use_piex = false
skia_use_perfetto = false
skia_use_x11 = false
skia_use_gl = false
skia_use_vulkan = false
skia_use_partition_alloc = true
GN
cat out/render_cpu/args.gn
sha256sum out/render_cpu/args.gn skia_cpu_baseline.cc
# An incomplete allowlist/toolchain is a blocker, not permission to fetch
# additional repositories or use an unpinned compiler.
timeout 180 bin/gn gen out/render_cpu
timeout 1800 third_party/ninja/ninja -j2 -C out/render_cpu render_cpu_baseline
test -x out/render_cpu/render_cpu_baseline
sha256sum out/render_cpu/render_cpu_baseline
ldd out/render_cpu/render_cpu_baseline
printf '%s\n' "$SKIA/out/render_cpu/render_cpu_baseline" > "$RECORD"
echo "SKIA_NATIVE_CPU_BUILD_PASS pinned native binary built; cross-backend timing is separate"
