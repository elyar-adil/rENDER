# Mainstream browser acceptance: real routes and video

A site is accepted only when a native rENDER window completes the representative
user workflow. A URL load attempt, an API's presence, or a synthetic fixture is
not site acceptance. No host-specific compatibility branches are permitted.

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

Dependency: [ps-rust_h264 0.5.0](https://docs.rs/crate/ps-rust_h264/0.5.0)
(MIT OR Apache-2.0), pure Rust, pinned in Cargo.lock with registry SHA-256
`dcb00c4856636fa729a6d913c71cf86c8d4761395b143f0554589c82d00412fa`.
The exact published decoder source compiled directly with rustc 1.88.0.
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

## Next gates

1. Real AAC/Opus audio output and clock synchronization; multi-buffer
   audio/video MSE and buffering, discontinuity and error recovery.
2. HTTP Range, cancellable streaming resource loading, off-UI-thread
   demux/decode and eviction; measure frame cadence and memory.
3. Other common video codec paths (VP9/AV1 and WebM), adaptive track/codec
   switching, more MSE API semantics and public-site end-to-end verification.
4. Continue JS/DOM/CSS standards and actual route verification, including
   scrolling/input and latency; report each site's public workflow separately.
   Do not mark authenticated flows passed until directly authorized and tested.
