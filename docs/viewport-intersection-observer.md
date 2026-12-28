# Viewport IntersectionObserver threshold delivery

The existing observer exposed `rootMargin` and `thresholds` but ignored them
when evaluating viewport geometry. Every installed geometry or viewport
change queued entries for every observed target, even when its intersection
state had not changed. Infinite lists and lazy component loading depend on
callbacks when the configured threshold changes, not on every frame.

This change records a parsed implicit-root margin and sorted, validated
thresholds independently of the mutable JS property objects. Root margin
shorthand expands to four values, percentages use the root width (also for
vertical margins), and absolute units use CSS pixels. The per-target record
contains the last delivered threshold index and intersection boolean. A
first observation or either kind of crossing produces an entry; unchanged
buckets produce no entry allocations or callback, even if the exact ratio
changes inside the bucket. Edge adjacency is still intersecting at ratio
zero; disjoint intersection rectangles are zero. Entries constructed for one
callback are held as transient heap roots until the callback completes.
Observers with no remaining targets are no longer retained by the active
observer list, and re-observing starts a fresh first observation. The queued
microtask is not removed from before the shared microtask cursor.

## Real browser reference

Official Chrome for Testing headless shell 159.0.8154.112, driven by real
local CDP and timer-separated scrolls (not virtual-time frame suppression),
800×700 viewport with a 100×100 target at (5,800). `rootMargin:'100px 0px'`
normalizes to `100px 0px 100px 0px`, and `threshold:[1,0.5,0]` sorts to
`0,0.5,1`. The expanded root height is 900 and top is −100. Initial ratio 0
is intersecting; scroll offsets 0,25,60,110,900 do not generate entries.
Offsets 50 and 100 report ratios 0.5 and 1. At 1000 the target touches
the opposite root edge with true/0; 1001 reports false/0 and the zero
intersection rectangle; returning to 0 reports true/0. The reduced runtime
test matches all these values and rectangle coordinates. The option test
also checks actual Chrome normalization and invalid values and verifies
percentage margins resolve against width.

A second real Chrome fixture uses a 400×300 viewport and 100×100 sentinel
at (5,400), with an actual local HTTP request `/row` triggered by crossing
0.5. Scroll stages [0,25,50,60,100,110,500,600,601,0,150] result in precisely
seven callbacks, ratio/intersecting pairs `true:0`, `true:0.5`, `true:1`,
`true:0`, `false:0`, `true:0`, `true:1`, all with expanded root height 500,
top −100. Final scroll 150, one HTTP request and green sentinel. The
browser entrypoint regression checks that same DOM log, requested row, and
actual green pixel. All content is authored locally.

## Remaining scope

This is a bounded implicit-root, ordinary document-space geometry fix, not
full Intersection Observer or modern website conformance. Explicit nested
root clipping, transformations, per-scrollport clipping, complete WebIDL
option/iterable/accessor behavior, `takeRecords` queue semantics, and the
specification's rendering-task delivery model remain open. The existing
microtask delivery mechanism is preserved; it has not become a standards
complete event scheduling implementation. No live website, performance
percentage, or full WPT pass is asserted.
