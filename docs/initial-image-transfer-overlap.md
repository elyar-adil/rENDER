# Initial image-transfer overlap

The native shell already queues the first external stylesheet and classic script
batches before the first styled render. A parsed, ordinary eager image used to
wait until script preparation or a committed render before entering the worker
pool. With a free worker, that additional dependency is unnecessary.

A single ordinary HTTP(S) element image may enter the existing bounded worker
pool after critical stylesheet/script submissions, only when the pool has more
threads than this initial critical batch. It is transport-only until the normal
accepted-layout image planner takes it over. That planner performs the normal
cookie/cache/request decoration, source and viewport identity checks, limits,
lazy selection, decoding and DOM event delivery. A stale URL/snapshot/context,
changed request policy/cookie/cache epoch, or missing normal admission cancels
the hint rather than publishing stale pixels. The accepted planner submits its
other members regardless of the early handle's readiness. A document switch
cancels both ordinary and early images; an already-collected previous-document
completion cannot be attributed to the replacement.

The hint excludes picture, srcset, sizes, loading=lazy, fetchpriority=low,
posters and CSS resources. It neither creates threads nor relaxes resource
limits. It is intentionally limited to one active-tab initial image in this
slice, not an unbounded preload scanner or a claim about whole-page throughput.
The ordinary planner also waits for an accepted initial viewport instead of
choosing responsive candidates while stylesheet-dependent layout is absent.

## Evidence

Exact production base: 65a7bde404b5b80a6961d9e320fa97b5b6105001. Neutral local
HTTP test peers, actual native BrowserApp, render and transport workers. Three
transfer threads, held initial CSS and script responses, authored green 60x40
SVG. Baseline image did not enter the peer during the one-second held-response
gate; candidate entered while both responses remained held. Both delivered
green content. An independently run Chrome 159 headless-shell fixture confirmed
eager hero request arrival while CSS and script responses were held. This
is a dependency-order observation; the artificial gate waits and noisy cloud
host do not establish a causal whole-page speedup.

The new native tests also cover held hero versus independently admitted and
decoded responsive 800w candidate at accepted viewport, preserved request
cookies, one load event per decoded element, non-blocking deferred lazy image,
document load waiting for eager members, verified delivered pixels, old
document replacement cancellation and no stale image publication. Existing
two-worker initial CSS/script first-paint overlap retained exactly 403,200
framebuffer words across its previous fallback/early controls. Existing native
lazy scroll and viewport-resize promotion passed. No live-site, Chrome speed,
default headless scheduling, media decoding or general preload claims.
