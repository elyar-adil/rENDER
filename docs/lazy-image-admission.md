# Bounded viewport-aware lazy image admission

Explicit connected HTML `img loading=lazy` elements no longer enter an
unconditional eager image transfer batch. Discovery and source choice
remain unchanged (including picture/srcset/sizes); only transfer admission
changes. The scheduler waits for accepted layout and requests images in
or within a conservative 1250 CSS-pixel margin of the root viewport.
Ordinary, invalid/default eager loading, detached images, CSS images and
video posters retain eager admission. Transformed, fixed, sticky,
separately rooted and nested scrolling/clipping geometry, or geometry
whose usable border box cannot be established, conservatively retains the
previous fetch path. The first layout's declared/CSS dimensions are not
changed. No already loaded resource is discarded to reduce memory.

Deferred keys are not marked attempted. A fresh accepted layout, source
mutation, loading attribute change, resize or scroll can promote them
through the same network/decode/state/error/event pipeline. Native
admission keeps only deferred root rectangles tied to the exact accepted
full fragment-tree identity, document revision, stylesheet generation and
viewport. A normal wheel event does not trigger an additional full
image discovery unless a valid deferred rectangle enters the viewport
margin. Document replacement discards these scheduling records. Eager
requests take priority; a native lazy-only pending batch does not block
document load, while newly introduced eager work still does. The
synchronous headless runner lets normal document load settle before
starting near-lazy work, with a bounded final-render admission fallback
for visible resources when the document cannot settle. Offscreen sources
retain their pending state and zero natural size until actually loaded.

This is a bounded root-viewport scheduling implementation, not a claim
of complete HTML lazy-loading conformance or nested scroll-specific lazy
admission. In particular the synchronous runner and native asynchronous
shell do not promise identical event timing, but neither silently treats
deferred resources as completed. Existing resource limits, origin and
request identity, resolution, and image decoding are unchanged.

## Actual entry-point regression controls

Headless loopback request/PNG/DOM tests check initial eager/near/far
admission, document load with still-pending lazy sources, source
replacement before scroll promotion, selected picture/srcset candidate,
loading-to-eager mutation, and conservative fixed/nested fallback.
The native held-response test runs the actual shell network and render
workers: a near lazy response can remain held while document load
completes, two far wheel steps do not fetch the distant image, accepted
root scroll and larger committed viewport promote the respective
resources, and prior live images remain loaded. Native geometry records
cannot trigger extra planning after the remaining deferred set is empty.

## Matched locally authored large-image memory controls

One host, Linux x86-64, Rust 1.101.0, locked release profile, 1180×780
DPR1 viewport. Forty independently generated 1024×768 JPEG images
represent 120 MiB of full decoded RGBA source pixel data; a long article
feed displays them at 320×180 with ordinary text, card layout and inline
SVG. Initial lazy, all-eager and actual far-scroll variants use the
same images and layout, with a scripted 1.8-second idle hold after the
visible target completes. A/B/B/A fresh headless processes, direct
loopback fixture transport, no external requests, separate saved binaries
for the baseline 0266528627bfa164f2ee54a3f2a2e2303ca139c9 and the
candidate. Local diagnostic replay access was disabled for these
loopback fixtures. Peak process RSS is kernel wait4 ru_maxrss; sampled
private memory is private clean+dirty from procfs, taken every 20 ms.
Reported values are medians of two observations per build. Settled
private memory uses each run's median last 20 samples.

| Authored fixture | Baseline peak RSS MiB | Candidate peak RSS MiB | Baseline settled private MiB | Candidate settled private MiB | Actual images loaded before exit |
|---|---:|---:|---:|---:|---|
| Initial lazy | 174.95 | 66.61 | 174.28 | 65.92 | 40 → 6 |
| All-eager negative control | 176.52 | 177.28 | 175.78 | 176.50 | 40 → 40 |
| Actual far-scroll lazy | 175.62 | 86.70 | 174.88 | 86.05 | 40 → 12 |

All 12 runs exited normally, zero failed images and timeouts, with
byte-identical complete visible RGBA and DOM bytes and identical reported
geometry within each four-run group. Each run reached the final scripted
idle title; the scroll group loaded the visible destination image and
painted its exact pixels. Images not yet needed by the viewport are
deferred, not deleted; more can load over time as the document is
explored. The all-eager case shows no material memory improvement, as
intended. These are synthetic positive and negative controls, not a claim
about every website, full native process idle memory, or speed relative
to another browser.
