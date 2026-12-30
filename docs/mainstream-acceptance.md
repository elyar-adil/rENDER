# Mainstream browser acceptance: real routes and video

A site is accepted only when a native rENDER window completes the representative
user workflow. A URL load attempt, an API's presence, or a synthetic fixture is
not site acceptance. No host-specific compatibility branches are permitted.

## Experience release gate

Standards tests (WPT and Test262) remain regression gates; their aggregate
scores alone do not accept a release. A reftest can pass while both its test
and reference are rendered incorrectly. Investigate lost passes using an
independent Chromium geometry/visual oracle rather than preserving the same
incorrect output. Do not alter expectations or remove difficult test cases
to improve the score.

The primary acceptance evidence must use the same content, viewport, device
pixel ratio, scroll position, and interaction sequence in rENDER and Chrome
on the same hardware. For public routes, exercise Google search, Zhihu
navigation, X scrolling, Bilibili and YouTube playback, and ChatGPT composer
input; include real React and Vue applications. An authorized local archive
can establish layout correctness but cannot establish live scripting,
authentication, streaming, or network performance. Never commit a user's
private capture, screenshot, raw DOM, or personal data as a test fixture;
derive neutral minimal regressions instead.

Record the first useful frame and input-to-visible latency, scroll and
animation presentation frame-time distributions, peak and steady memory,
multitab behavior, and actual video cadence and A/V synchronization.
The target on a 120 Hz display is a sustained frame-time P95 of at most
8.33 ms for representative scrolling and animated effects, not merely a
fast median or an internal raster microbenchmark. Report device refresh rate,
CPU/GPU path, visible resolution, cold/warm cache, and rejected compositor
frames. Test true 4K playback at the source cadence, not just decode or
a declared supported format. Compare numbers to Chrome without claiming
a speed advantage unless the relevant measured workflow supports it.

## Public routes checked (2026-12-24, engine 2ee3157a)

Native Linux X11 windows with fresh profiles attempted the following public
routes independently. All five displayed a load error after the configured
environment proxy refused the TCP connection. No proxy bypass was attempted.
Consequently there is no evidence of live site compatibility, load speed or
user interaction on these five routes in this environment.

| Route | Required native acceptance workflow | Observed |
| --- | --- | --- |
| YouTube | load browse/watch UI, actually present moving video, play/pause/seek, audio with A/V sync | TCP refused; not verified |
| X | public timeline or post, scrolling and interactive controls | TCP refused; not verified |
| Bilibili | public video page, video playback and controls, audio with A/V sync | TCP refused; not verified |
| Zhihu | public question/article, readable layout and navigation | TCP refused; not verified |
| ChatGPT | public UI, editable composer; authenticated messaging only with authorized access | TCP refused; not verified |

Authenticated routes, posting and login are separate tests; none were attempted.

## First media milestone

Progressive MP4 with bounded, 8-bit 4:2:0 AVC video can load in a DOM video
element, expose actual duration/dimensions, decode B-frames in PTS order,
present pixels, and respond to play, pause and seek. Audio is not decoded:
this is a **silent-video milestone**, not YouTube/Bilibili support.

The workspace patches [ps-rust_h264 0.5.0](https://docs.rs/crate/ps-rust_h264/0.5.0)
(MIT OR Apache-2.0) with a [local copy](../vendor/ps-rust_h264-0.5.0/).
The original crates.io archive has SHA-256
`dcb00c4856636fa729a6d913c71cf86c8d4761395b143f0554589c82d00412fa`.
The local changes resolve reference list modifications against the entire
decoded picture buffer, account for frame number wrap in progressive P
references, memory management and type 2 picture order, and remove a rounding
bias from 4:2:0 chroma DC dequantization.

Run the decoder regressions separately from the workspace with
`cargo test --manifest-path vendor/ps-rust_h264-0.5.0/Cargo.toml`.
The published archive excludes upstream test media. Tests requiring those
files can be run with `--features upstream-testdata` after restoring the
upstream `testdata` directory. The generated picture tests run by default.

The decoder has a picture-memory limit; the embedding bounds resource size,
sample tables, retained and reorder pictures, and work per presentation turn.
These bounds do not imply full adversarial-media certification.

The checked-in silent synthetic fixture has no external recording or audio.
Generate it independently using FFmpeg (test-generation only):

```sh
ffmpeg -nostdin -hide_banner -loglevel error -f lavfi \
  -i 'testsrc2=size=96x64:rate=6:duration=2' -an -c:v libx264 \
  -pix_fmt yuv420p -profile:v high -g 12 -bf 2 -x264-params b-adapt=0 \
  -colorspace bt709 -color_primaries bt709 -color_trc bt709 -color_range tv \
  -movflags +faststart -y crates/render-js/tests/fixtures/progressive-avc-silent.mp4
```

Checked-in SHA-256:
`9f70a71acea5b2105a3c1ba7d47f0256652dff7a1bff7b9e604e3cdc6e05bbd9`.
Tests verify 12 actual PTSs and independent reference RGB pixels, DOM state and
events, and negative/budget cases. A native-pump regression checks that media
alone schedules a clock wake, publishes changed pixels and remains stable
while paused. Offscreen rendering of the local HTML fixture produces the
actual decoded video image, not a poster.

The WPT file `html/semantics/embedded-content/media-elements/mime-types/canPlayType.html`
at pinned revision `c7fdee80f3f17b4e9813964916afdfd57ace863f` was run with
the original WPT harness. It identified incomplete capability declarations:
AVC codec-specific probes conservatively return `maybe` rather than
`probably`, because no full profile coverage is established. Unsupported
audio and other video codecs remain optional precondition failures; a WPT
run is not a claim of complete media conformance.

## Native acceptance evidence

The actual X11 window, using the native browser entry point with a fresh
profile and real button input, presented the timestamped synthetic image.
The original 2-second fixture was exercised in exact baseline release
`2ee3157a` and the initial optimized AVC candidate (binary SHA-256
`eae7626f81b651c63a8bd395d369bc265cbf08ccd2b626c3b5e1cfb9c41c70ca`).
Pixel differences are from the same 375 × 245 crop of the visible video
area, not internally composed raster output:

| Pair | Baseline changed pixels | AVC candidate changed pixels |
| --- | ---: | ---: |
| Before playback → first playing capture | 0 | 91,875 |
| First → second playing capture | 0 | 71,847 |
| Paused → 0.5 s later | 0 | 0 |
| Paused → seek to 0.500 s | 0 | 72,245 |

Baseline had no decoded frame and duration was `NaN`. The candidate showed
the fixture's actual burned-in 00:00:00.500 timestamp and DOM duration 2,
dimensions 96 × 64. These are functional observations, not FPS claims.

The subsequent clock-event correction was tested on exact debug binary
SHA-256 `9d1938139900a5d1af1ee78aeec1a0b48a521b429a819020162b83ce2d993749`
with an independent, 6-second version of the silent synthetic pattern
and longer capture waits. Play-to-play changed 86,809 crop pixels, pause
remained pixel-identical, and seek changed 84,549 pixels. Actual native
listeners observed 12 distinct trusted `timeupdate` values during otherwise
idle playback, then exactly one trusted original-target `seeking`,
`timeupdate` at 0.5, and `seeked`, in order, while paused. Clock events use
a bounded media-element task source rather than waiting for unrelated
input; see the [HTML media element processing model](https://html.spec.whatwg.org/multipage/media.html).

The final original-harness WPT capability probe reported 21 pass,
33 optional-precondition results, and 5 fail (four codec-specific
`probably` assertions and one container/codec consistency assertion).
No full media conformance or public-site playback is inferred.

## Fragmented MP4 milestone (engine-level)

The incremental ISO BMFF parser accepts a complete initial `ftyp/moov` and
independent, contiguous AVC `moof/mdat` pairs. It verifies track/default
identity, movie-fragment-relative run offsets, signed composition offsets,
sample ranges inside mdat, and input, sample and box limits. Partial appends
are held until a complete segment arrives; malformed input poisons the stream.
The typed video pipeline appends verified sample tables without replacing or
prematurely flushing the decoder, reports a real contiguous retained range,
stalls if no next picture is available, and ends only after explicit finish.

A second self-generated silent fixture contains 24 High-profile B-frame
pictures across two fragments, no audio:

```sh
ffmpeg -nostdin -hide_banner -loglevel error -f lavfi \
  -i 'testsrc2=size=96x64:rate=6:duration=4' -an -c:v libx264 \
  -pix_fmt yuv420p -profile:v high -g 12 -bf 2 -x264-params b-adapt=0 \
  -colorspace bt709 -color_primaries bt709 -color_trc bt709 -color_range tv \
  -movflags +empty_moov+default_base_moof+frag_keyframe+negative_cts_offsets \
  -use_editlist 0 -y crates/render-js/tests/fixtures/fragmented-avc-silent.mp4
```

Checked-in SHA-256 `1da08f57932597341b1fff0836c27ce1091a1ab8be9fa1050a470799fa040bed`.
Packet offsets and relative PTS are independently checked with ffprobe; its
one-frame signed-CTS normalization is explicitly separated from the raw
`tfdt + trun CTS` media timeline. Independent FFmpeg RGB pixels and complete
incremental vs whole-file decoded pictures are compared. An independent 6-second, three-fragment version was tested through an actual
native X11 window using the initial candidate (debug browser SHA-256
`0634ad367ce36a3ea73a1ce564e0f0d793bf62a2b5220fbcc3111fbf3b1316c1`).
The visible video crop changed 91,875 pixels from black, 86,809 between
playing captures, zero while paused for 0.5 seconds, and 82,694 after seeking
to the actual burned-in 0.500s frame. The DOM reported duration 6 and
96×64 video dimensions. Twelve distinct trusted timeupdate callbacks
preceded a pause; seeking, timeupdate at 0.5 and seeked each targeted the
original element in order. This native check covers fully buffered fragmented
playback, while the incremental typed API is covered by the real decode tests.

## DOM Media Source milestone (single AVC video track)

The typed incremental parser/decoder is now connected to an actual limited
`MediaSource` / `SourceBuffer` DOM surface. A document-scoped unpredictable
object URL attaches to a connected video and queues a trusted `sourceopen`
even when the page is otherwise idle. Revocation removes the lookup, not an
existing attachment; changing source closes it, invalidates the old buffer
and prevents queued old append work from publishing frames. URL and attached
source roots, live buffer lists and queued media event/append targets are
traced by the collector.

One contiguous single-video AVC `SourceBuffer` supports bounded asynchronous
`appendBuffer(BufferSource)` with an immutable input snapshot, synchronous
`updating`, actual media task-source `updatestart/update/updateend` and error
handling, real retained `TimeRanges`, and explicit `endOfStream()`.
The initialized buffer shares the same decoder with the DOM video;
pending `play()` resolves only once a real frame exists and the playing
task runs. On missing media the clock stalls, then resumes when another
complete fragment arrives. Actual Page tests use the checked-in silent AVC
fixture to verify [0,2]→[0,4] buffered times, decoded frame publication and
no advancement during starvation, end at 4 s after explicit EOS, original
trusted event targets, byte snapshot semantics, revocation, malformed input,
queued source switching, and collector lifetimes.

An actual native Linux X11 window was exercised with a self-generated silent
6-second AVC file (three moof/mdat fragments) and real button clicks, using the
workspace-linked browser SHA-256
`15c4032ab57df00b403dc3ef383509618fc81c98c28d4004a7c72dda4c97e070`.
The video crop changed 91,875 pixels from black and 77,694 between playing
captures. It stopped at the actual 1.500-second picture with no EOS
(`readyState=open`); two captures during starvation differed by zero pixels.
Appending the remaining bytes changed actual buffered end 2→6 seconds and
resumed the playback clock at 1.5 seconds, changing 81,351 then 67,915 video
pixels in successive captures. Trusted sourceopen, append lifecycle and
playing/waiting events reached their original targets, and explicit EOS
produced a trusted sourceended and a final ended event at 6 seconds.
The evidence can be reproduced on a 1280×900 Linux X11 display with
FFmpeg, ImageMagick, Python/Pillow, X11/XTest and a built native browser:

```sh
python3 tools/test_native_mse.py target/debug/render-browser /tmp/render-mse-smoke
```

The official WPT `media-source/mediasource-is-type-supported.html` at
revision `c7fdee80f3f17b4e9813964916afdfd57ace863f` executed with its unmodified
testharness.js in the actual headless browser: **35 passes / 20 failures**,
harness status OK, all 55 subtests completed. Both AVC Main and Baseline
positives and all invalid/mismatched type negatives passed; remaining failures
are WebM/audio/combined-codec positives that this implementation truthfully
does not advertise. No external media recordings were needed.

This is **not full MSE or public-site playback support**. Only a single
contiguous, independent-sync-started MP4/AVC video buffer is supported,
limited to the existing 16 MiB retained media budget. No long-stream eviction,
arbitrary removal, mode/timestamp offset edits, re-opening ended streams,
audio/multiplexed tracks, adaptive codec changes, discontinuities, encrypted
media, cross-document object URL transfer, HTTP Range, or worker MSE yet.
MSE decoding/parsing remains on the bounded media task path; frame pacing and
threading require continued work. No assertion about YouTube or Bilibili
playback follows from this local synthetic milestone.

## Native high-resolution media cadence baseline

On exact optimized MSE master `048e568301e8aea963bfa4ae3bec687268edff3a`,
native binary SHA-256
`5b463cf5fdd680504ad6272a7b210670c96ffbe058768a919fe110ea91ba58ad`,
a Linux X11 window presented local 30 fps, six-second silent synthetic AVC
fragmented clips from actual loopback HTTP fetch + MSE. The cloud environment
could not create its GPU surface and the browser used the real CPU
softbuffer presenter. The visible frame identifiers were burned into the
encoded pictures and independently verified by FFmpeg to be exactly 0–179
for each source. All three browser runs resolved play, received trusted EOS at
media time six, and accepted a trusted foreground click. The measurements
are native-window observations, not inferred decoder completion counts.

| Encoded resolution | Distinct visible IDs observed | Observed cadence | EOS wall time | Click to visible marker | Peak process RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| 640×360 | 155 | 26.13/s | 6.03 s | 70 ms | 283.6 MiB |
| 1280×720 | 117 | 20.11/s | 6.04 s | 84 ms | 293.8 MiB |
| 1920×1080 | 18 | 2.26/s | 8.19 s | 3074 ms | 342.1 MiB |

X11 sampling median was 16.79 ms, with 3/1/3 intervals longer than a 33.3 ms
frame period respectively. Observed gaps can still reflect sampling or
dropped presentation frames and are not an exact decoder-drop metric. The
1080p result is unacceptable for interactive browsing: the UI's media tick
synchronously pulled up to eight decoded frames, including AVC decoding and
full-resolution color conversion, before returning to foreground events.
The result does not measure macOS/Metal or hardware video decode.

The native asynchronous MSE path separates those expensive media tasks from
the UI: the page retains ownership of the parser, sample PTS permutation,
clock and trusted event sequencing; a bounded background codec worker
accepts up to four pending raw access units (8 MiB each) and at most one
bounded RGBA picture per result (1920×1088×4 bytes). Four workers are allowed
process-wide. Generation-stamped cancellation discards stale seek work;
dropping or switching the page disconnects the worker without a UI-thread
join. True byte starvation, queued decode and EOS are distinct. The
deterministic typed/headless path remains synchronous. Immutable shared RGBA
frames avoid an extra whole-picture copy when publishing an already decoded
frame to the paint phase. Progressive MP4 still uses its synchronous first
picture approval path; this stage is native MSE only, not all-media support.

Reproduce the native measurements with a 1280×900 Linux X11 display, DPR 1,
FFmpeg, X11/XTest, xwininfo, ImageMagick and Python; use a fresh browser
profile and an optimized native browser for each run:

```sh
python3 tools/test_native_mse_cadence.py target/release/render-browser /tmp/render-720p 1280x720
RENDER_BENCH_FIXTURE=/tmp/render-720p/benchmark-silent.mp4 \
  python3 tools/test_native_mse_cadence.py target/release/render-browser /tmp/render-720p-repeat 1280x720
```

The optional fixture environment variable reuses the exact encoded bytes
rather than re-encoding for a controlled comparison.

For opt-in diagnostic runs, `RENDER_VIDEO_PROFILE=1` logs actual codec and
color-conversion time, decoded/published picture counts and runtime/image
publication time. `RENDER_STAGE_TIMING=1` logs the document render stages
including CPU raster. `RENDER_VIDEO_SYNC_DECODE=1` selects the native
synchronous control path. These switches are for diagnostic A/B only, not
site-specific behavior or a hardware acceleration claim.

### Actual native async A/B (optimized, diagnostics off)

Exact optimized native candidate source `9a55e00d2251955fd2e5bb2ff13c8113b95a6bb1`,
tree `22bb0b9e3d0095e43d2d93d5432f89ba6aa3be2d`, executable SHA-256
`4d5d15c0bf6926073a41730b583e07e4c2d97c1e344f4e30af54cac93113fbba`.
Both controls used the **same executable** and byte-identical source clips;
each run used a fresh profile and actual X11 window with CPU softbuffer.
The synchronous control set `RENDER_VIDEO_SYNC_DECODE=1`. Both modes
completed all three six-second 30fps clips with real play, foreground
click and trusted EOS. No decoder error was reported.

| Source | Observed visible IDs, sync → async | Visible cadence, sync → async | Foreground click, sync → async | EOS wall time, sync → async | Peak RSS, sync → async |
| --- | ---: | ---: | ---: | ---: | ---: |
| 360p30 | 169 → 174 | 28.44 → 28.81/s | 50.4 → 49.4 ms | 6.04 → 6.09 s | 283.8 → 286.9 MiB |
| 720p30 | 106 → 151 | 18.74 → 24.10/s | 117.8 → 33.9 ms | 6.15 → 6.39 s | 289.9 → 330.8 MiB |
| 1080p30 | 20 → 176 | 2.99 → 25.43/s | 2622 → 33.7 ms | 6.75 → 7.09 s | 336.9 → 358.7 MiB |

1080p achieved **8.51× observed visible cadence and 77.8× lower
click-to-visible latency** versus the same-binary synchronous control,
and 11.27× visible cadence versus the earlier 2.26/s master observation.
It still did **not** play the six-second 1080p30 clip in six wall seconds:
true 30fps and 4K acceptance remain open. This is one controlled pair per
resolution, not a production percentile guarantee. 1080p active process
CPU increased from 6.98 to 11.79 CPU seconds because the improved path
actually presented many more pictures; memory remains explicitly bounded.
The X11 sample median was 16.79 ms, but one async 1080p interval reached
220 ms; the four observed ID gaps are therefore not asserted to be
decoder or presenter drops.

Separate diagnostic-enabled 1080p runs both decoded the complete **180
pictures**, and the presentation stage published **22 sync vs 177 async**;
the window sampled 17 vs 177 IDs. This distinguishes actual decoder output
from presentation catch-up and sampling. Codec work was approximately 26.72
ms/picture (sync) and 32.07 ms/picture (async with concurrent rendering and
logging); full YUV→RGBA conversion was 13.14/13.15 ms/picture. Median
runtime per changed publication fell from 262.81 ms to 0.138 ms; image
store publication took 1.02/1.27 ms, CPU raster 7.89/9.56 ms. These
diagnostic stage times are not the diagnostic-off A/B measurements and
do not establish a GPU texture-upload timing. The remaining bottleneck is
serial codec work plus full-resolution color conversion, not the old
UI-thread decode batches.

Actual optimized native semantics separately passed MSE stall at 1.5 s,
visible freeze and resume, trusted append lifecycle and EOS at media time
six. An independent 36-frame silent fixture in the actual native window
verified pause pixels identical, exact 4.0 s seek ID 24, backward 0.5 s
seek ID 3, final EOS ID 35 and source detach clearing the old video
pixels without stale publication. Existing progressive pause/seek and
trusted events passed unchanged. The final native-MSE-only wake cadence
does not change the progressive 33 ms timer.

## 4K video acceptance target

The portable synchronous AVC decoder remains intentionally bounded to
1920×1088. The native asynchronous MSE path has a checked dynamic UHD tier
(up to 4096×2160 and supported AVC level 5.2 SPS, bounded reference/picture
bytes), with immutable YUV420 planes rather than full RGBA frame copies.
A 3840×2160 8-bit YUV420 frame is about 11.9 MiB; packed RGBA is about
31.6 MiB. A real Linux X11 software-path validation of the native AVC tier
at public commit `22631a6d905771403ed8f03812d8e45dd65ee0ec` decoded actual 4K
30fps and 60fps sources, and verified 1:1 distant one-pixel source detail
without scaling. Observed cadence was only about 11.2 and 11.4 fps,
respectively, so this is a functional source-resolution milestone, not
real-time 4K30/60 or hardware acceleration. Do not advertise 4K based on a
MIME flag, upscaled image, reduced source resolution or a decoded single
frame.

The next milestones are:

1. Retain checked immutable YUV planes or a real native surface rather than
   unnecessarily allocating/copying a full RGBA frame on every decode.
   Preserve exact BT.601/709/full/limited color and crop semantics; add
   matrix/format coverage as independently tested. Use bounded dynamic
   credits by actual coded dimensions, reference count and bytes across
   worker results/history/media tabs. No blind memory-cap growth or unsafe
   sharing across generations.
2. Optimize the measured color-conversion and scalar decoder hot paths,
   preserving exact reference state/PTS. Investigate independent IDR/GOP
   parallelism only when dependency isolation is actually verified; cap
   predecode bytes and preserve presentation order. The portable backend
   remains available.
3. Add optional capability-probed platform decoding (macOS VideoToolbox,
   Windows MediaFoundation/D3D, Linux VA-API where supported) and native
   YUV presentation. Require the actual backend to accept the codec/profile,
   coded size and output surface; fall back explicitly when unavailable.
   Cloud X11 software-only evidence cannot certify hardware acceleration.
   Later verify common VP9/AV1 profiles and audio/A-V clock synchronization.
4. Bounded streaming/fragment eviction and range requests must support
   sustained 4K streams without accumulating compressed bytes; the current
   16 MiB retained input is not sufficient for arbitrary long 4K media.
5. Independently generate and verify actual 3840×2160 AVC 30fps then 60fps
   silent test clips (actual coded dimensions, independently decoded ID
   sequence), test both a real 4K display/surface and ordinary viewport
   scaling, and verify color/pixel quality against the decoded source.
   Native-window acceptance requires real play, pauses, seeks, EOS,
   continuous observed frame cadence near the source rate, near-real-time
   wall playback, foreground click latency below 100 ms under load, and
   measured CPU/RSS/queue limits. Repeat the controlled comparison,
   distinguish sampled/published/decoded frames, and report any platform
   where hardware or real-time throughput is unverified.

Only actual continuous full-resolution native evidence may promote real-time
4K support. No silent downgrade, public-site compatibility claim or hardware
claim follows from the functional native AVC source-resolution milestone.

### Experimental native AV1 WebM, Linux only, disabled by default

A separate optional AV1 worker tests a single-video WebM MSE path without
adding an AV1 decoder to the default workspace or installation. Build it only
on a Linux system with the development files for the existing dav1d dependency
available through pkg-config:

```sh
cargo build --release --locked -p render-browser --bin render-browser
cargo build --release --locked --manifest-path tools/av1-worker/Cargo.toml
cp tools/av1-worker/target/release/render-av1-worker target/release/
RENDER_EXPERIMENTAL_AV1_MSE=1 target/release/render-browser
```

The worker must be the regular sibling `render-av1-worker`; the browser starts
it through the fixed `/usr/bin/prlimit` path, with a verified 320 MiB hard Linux
address-space limit, sanitized environment, bounded generation-tagged binary
IPC and a watchdog. No default build, package or `headless` mode advertises AV1.
The experimental native MSE type accepts only `video/webm` with one explicit
short `av01.0.<level>M.08` Main-tier 8-bit codec string at level index ≤13.
Actual stream configuration, dimensions and decoded picture layout are
checked again. The supported decoder subset is planar 8-bit 4:2:0.

The scope is contiguous, constant-frame-duration, one-visible-video-track
WebM with no lacing, encryption, track changes or invisible packet support.
No silent resolution downgrade is allowed. The global worker pool reserves
its process cap, bounded input and result planes until actual worker exit
(≤512 MiB reserved worker memory). Browser presentation history, reorder,
retained compressed input and raster caches have separate limits; this is
**not** a 512 MiB entire-browser RSS guarantee. The retained WebM input is
currently capped at 16 MiB, so sustained video without removal/eviction is
not supported. Audio, A/V sync, VP9, high-bit-depth and adaptive switching,
progressive WebM playback and other platforms remain open.

Actual locally generated silent 3840×2160 clips are required for every speed
claim. The software-only Linux X11 test checks actual decoded identities,
true 1:1 distant single-pixel detail through a clipped full-size element,
ordinary viewport scaling, EOS, starvation and seek generation. It does not
certify real-time 4K60, a full 4K native display/surface, hardware acceleration,
or any live YouTube/Bilibili site workflow. The X11 CPU-presenter request-size
limit was observed at a full 3900×2316 window; no downscaled stand-in is treated
as full-size display validation.

## Next gates

1. Complete true real-time 1080p and actual 4K30/60 acceptance above,
   including measured codec/color conversion, dynamic bytes and optional
   native hardware surfaces. Continue real AAC/Opus audio output/clock
   synchronization and multi-buffer audio/video MSE; no fake audio support.
2. HTTP Range, cancellable streaming resource loading, off-UI-thread
   demux/decode and eviction; measure frame cadence and memory.
3. Other common video codec paths (VP9/AV1 and WebM), adaptive track/codec
   switching, more MSE API semantics and public-site end-to-end verification.
4. Continue JS/DOM/CSS standards and actual route verification, including
   scrolling/input and latency; report each site's public workflow separately.
   Do not mark authenticated flows passed until directly authorized and tested.
