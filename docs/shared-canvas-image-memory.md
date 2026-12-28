# Shared decoded image storage for Canvas

An ordinary decoded HTML image already has immutable, reference-counted
straight RGBA storage. The native and headless page loaders previously copied
every decoded image into a second, eagerly premultiplied Canvas bitmap, even
when the page never used Canvas. They also allocated a temporary straight
RGBA byte vector during installation. Canvas now retains the existing decoded
image allocation and premultiplies each sampled pixel before interpolation.
Mutable canvas sources still take the original independent bitmap snapshot.
Replacing, removing or clearing images and dropping page contexts release
their respective references; the existing decoder limits and Canvas output
resolution are unchanged.

For 12 distinct 1024×768 decoded images this removes 36 MiB of logically
redundant resident pixel ownership and a 3 MiB temporary conversion per
installation. Four 1600×1000 images remove 24.41 MiB and a 6.10 MiB temporary.
The legacy borrowed-image installation interface remains available, but only
the shared interface avoids copying a caller's borrowed buffer.

## Matched headless process measurements

Linux x86-64, rustc 1.101.0, locked release profile, baseline source
b7f97532397b0ecfc3410d356344d444e28016de and the shared-image production
changes in this patch, prior to two formatting-only semicolon additions
in the unit-returning dispatch. The matching release executables had SHA-256
72bc15a0949d0abbf00099feb971c70a3ea17c405f36fc5605dc741331090653 (baseline)
and 466d22bbccb3aafdf0797d1c146cd059001c35e7406af9c0f18a5503b7cdbaf9
(candidate). Both used a 1180×780 viewport, equivalent direct loopback
resource server, no external content, and fresh headless processes with
A/B/B/A ordering. Fixtures used locally generated JPEG gradients/geometric
images, text, SVG, and synthetic silent 160×90 AVC video. The font stylesheet
loaded but downloaded font count was zero; this is not a webfont result.

Uninstrumented process peak RSS (median of two observations, MiB):

| Fixture | Baseline | Candidate |
|---|---:|---:|
| Tiny repeated 16×12 image control, DPR1 | 62.74 | 62.38 |
| Image-rich portal, DPR1 | 140.54 | 103.99 |
| Four large article images, DPR1 | 119.29 | 94.63 |
| Portal with actual 650px scroll | 140.32 | 103.62 |
| Portal followed by actual same-tab navigation | 140.24 | 103.83 |
| Alpha source replacement and Canvas drawing | 64.43 | 64.41 |
| Image-rich portal, DPR2 | 161.79 | 128.40 |

RSS is kernel wait4 ru_maxrss (KiB); private clean+dirty sampled via
/proc/PID/smaps_rollup every 20 ms independently confirmed the portal DPR1
decrease (139.81 to 103.30 MiB). Separate glibc libmemusage-instrumented
four-run groups measured peak requested heap allocation, not RSS: portal
117.56 to 81.53 MiB, article 95.74 to 71.45 MiB and navigation 117.61 to
81.60 MiB. This measurement is distinct from the logical pixel ownership
calculation. The median last 20 private-memory samples after navigation
were about 82 MiB on both builds; no allocator-retention improvement is
claimed. Independent Page contexts are additionally covered by refcount
regression tests, not by a native multi-tab UI benchmark.

Across 40 runs (seven uninstrumented and three instrumented ABBA groups)
all four complete decoded output RGBA arrays per group were byte-identical,
as were DOM bytes and all recorded health fields including geometry except
elapsed time. All runs exited successfully without timeout or image failure.
Canvas actually loaded a second replacement PNG and performed nearest,
bilinear, alpha/composite and self-draw operations. The separate core tests
cover all 65,536 channel/alpha combinations, fractional interpolation,
clip/composite and replacement/clear/independent page lifetimes.

These are matched synthetic headless measurements on one platform, not a
claim about live sites, hardware media or desktop tabs. No performance
timing claim is made. Sampling straight source pixels trades eager
conversion/storage for per-sample premultiplication only when Canvas
actually draws a decoded HTML image; intensive repeated Canvas rendering
is a separate performance question.
