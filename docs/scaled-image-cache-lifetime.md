# Release decoded image ownership when the document goes away

The global scaled still-image cache used the decoded image's allocation
address as part of its key. A strong Arc kept that identity unique, but
also retained the original unscaled allocation after the last document,
scene, canvas or worker owner was dropped. The source and derived pixels
are distinct allocations. The existing cache budget admitted up to 48
entries and conservatively counted up to 8,388,608 combined source/derived
pixels, with a 2,097,152-pixel single-source and derivative cap. No cap or
logical accounting limit changes here.

A Weak identity still reserves the allocation address, without retaining
the original pixel Vec when every legitimate strong owner is gone.
Removing stale entries releases their cached scaled surfaces (except
surfaces independently returned to a live raster caller), FIFO keys and
logical charge. Cleanup runs on an uncached insertion, fresh full raster,
document replacement and native tab closure. Active sources and immutable
return values remain available; the sampling and all pixel math are
unchanged. Two concurrent identical derivative computations reuse the
first locked insertion rather than adding duplicate FIFO keys/charges.

The reference count can become zero only when the final strong owner has
actually released it. If a cancelled worker still owns an image, cleanup
does not remove its active cache entry; the original allocation is freed
on final worker release and a later cleanup removes the stale derivative.
This avoids force-releasing content still needed by a live render.

## Reproduction and validation

Baseline source: 0b2a695145a6fae5c3b71f237ec4fed55e864306 (the previous
shared-Canvas-image optimization). On an actual 1024×768 image the old
scaled-image cache retained one strong reference after the last source
owner disappeared, or 3 MiB of unscaled pixels per such source. The
baseline regression intentionally failed with strong_count=1, expected=0;
the candidate passes, keeps repeated active-source derivative identity,
preserves exact sampled pixels, and frees a stale derivative on cleanup
when its two independent raster callers also release it. A replacement
image of the same dimensions yields independent exact pixels.

A second test uses the actual native BrowserApp and process_page_render
worker without a platform window. Two tabs accept independent locally
authored decoded 1024×768 images, paint exact expected colors, and switching
back preserves the entire first frame. The old code failed on closing the
second actual tab: the page was gone but its original remained strongly
owned by the cache. The candidate releases that source on tab closure,
retains the first tab's live source, and releases the first on actual
same-tab document replacement and new-frame commit. The test injects the
already decoded resources at the existing image-store acceptance seam; it
does not pretend to test desktop window interactions or network fetching.

Correctness checks: exact candidate render-core 772 passed, 0 failed,
6 existing ignored; native browser 187 passed; headless runner 23 passed;
router history navigation 1 passed. Strict affected-package Clippy and
formatting, and site-neutrality (0 blocking violations) passed. The ignored
external official Test262/WPT tests require their pinned external checkout;
no complete external suite was run here.

## Matched release process memory

Linux x86-64, Rust 1.101.0, locked workspace release profile
(codegen-units=1, thin LTO, stripped symbols), 1180×780 DPR1 viewport.
The exact baseline release binary SHA-256 was
466d22bbccb3aafdf0797d1c146cd059001c35e7406af9c0f18a5503b7cdbaf9;
the distinct candidate was
e4de304d7456570af1eadf12ad9722e0c87ccb393786cb0e7ee9eddc22b6a700.
The baseline binary was saved before cleaning only affected release
artifacts and compiling the candidate from its independent source worktree.

Each process loaded four distinct authored 1600×1000 JPEG images, scaled
to 320×178 display boxes, with ordinary text, inline SVG and card/grid
layout from the same local loopback HTTP server. Two independent archive
sets contained different images. The navigation variants really loaded a
new lightweight document after the images arrived, then settled on its
final scripted title. An initially measured layout had fractional image
Y origins (102.697 and 406.168) and did not meet the existing whole-pixel
scaled-cache admission condition. Those negative controls are retained.
A second fixture variant used integral heading/line/row geometry; the
actual reported image origins were (53,68), (605,68), (53,334), (605,334),
with identical 320×178 display dimensions and the same full-resolution
source images. No image data or resolution was sacrificed.

A/B/B/A fresh-process runs, kernel wait4 ru_maxrss peak RSS, 20 ms procfs
private clean+dirty samples. Each reported number is the median of two
observations for each build. Settled navigation private memory is the
median of the last 20 samples in each run, then the median across runs.

| Fixture | Baseline peak RSS MiB | Candidate peak RSS MiB | Baseline settled private MiB | Candidate settled private MiB |
|---|---:|---:|---:|---:|
| Fractional active control | 94.61 | 94.57 | — | — |
| Fractional archive 0 navigation | 94.54 | 94.38 | 75.79 | 75.63 |
| Fractional archive 1 navigation | 94.32 | 94.48 | 75.70 | 75.78 |
| Integral active control | 94.73 | 94.35 | — | — |
| Integral archive 0 navigation | 94.77 | 94.32 | 94.17 | 75.56 |
| Integral archive 1 navigation | 94.72 | 94.61 | 94.08 | 75.76 |

Thus the positive cache-path navigation fixtures reduce settled private
memory by 18.61 and 18.32 MiB (19.8% and 19.5%), respectively. Their peak
RSS is essentially unchanged, because active documents retain their
full decoded pixels. The four originals occupy 24.41 MiB logically;
the measured private decrease is smaller, not an asserted exact allocator
free/reclaim ratio. The fractional cases do not show a meaningful effect.

Separate libmemusage-instrumented A/B/B/A groups did not show a material
peak requested heap reduction (fractional 71.46→71.45 MiB, integral
71.46→71.46 MiB); the integral group's settled private memory still fell
95.28→77.34 MiB. This is a lifetime/retention improvement, not peak or
active-document memory savings.

All 32 runs (six ordinary and two instrumented groups) had byte-identical
complete decoded RGBA output and DOM bytes across each group, equal all
health fields including geometry except elapsed time, and zero timeouts
or failed images. Every run loaded all four images. Every navigation run
actually reached the expected final URL, title and single navigation
count. These are authored synthetic, same-host release tests, not live
sites or physical desktop tab RSS measurements. No timing claim or Chrome
comparison is made.
