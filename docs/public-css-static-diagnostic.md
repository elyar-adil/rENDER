# Rust-only original CSS layout diagnostic

A deliberately limited next step after the [static-shell smoke](public-site-shell-smoke.md)
and the isolated [two-engine CSS replay design](public-css-layout-replay.md).
The Chromium sandbox gate failed on the hosted container's zygote chroot
operation. This workflow does **not** retry Chromium, weaken its sandbox,
or claim Chromium parity. It starts only when manually dispatched on master
or when this exact workflow file changes on master.

## What is and is not tested

Use the identical fixed public HTML root/text CSS prefetcher from
`tools/public_css_prefetch.py`, with the same domain/path/MIME/status/body
allowlist, no protected media fetches or playback, no cookies, accounts,
credentials, broader crawl, state changes, or access-control bypass. HEAD 405
may use the existing ordinary GET path; deny and unvetted redirects stop.
HTML document + selected author CSS only; no original-site JavaScript or
external media/assets, remote fonts, APIs, interactive actions, or new routes.

Before any public capture, build the actual Rust static example and run the
existing 12 prefetch policy tests plus diagnostic artifact tests and actual
synthetic Rust geometry/paint fixture. The renderer runs in a non-root,
network-none, read-only Docker container with zero effective capabilities,
no-new-privileges and default Docker seccomp, all explicitly verified.
The image has only native rendering dependencies, no Chromium or Playwright
runtime. Its official Ubuntu amd64 base digest is recorded and pinned before
build. Failure of the controlled isolation or renderer fixture skips every
public request. There is no exception or alternate browser fallback.

The existing Rust diagnostic-only example uses the real
`Document::parse_with_scripting(false)`, actual author stylesheet planning
and application, and real layout and CPU painting with system fonts. It
constructs no browser/JS runtime, network transport, external image/font/media
loader or file navigation. The only approved input/output files are the
bounded prefetch bundle, system font resources and evidence files, in an
isolated container with no user account files or credentials.

## Evidence

For each capture that has an actual verified document bundle, render at
1180×780 and 430×932, DPR 1, top and requested 500 CSS-pixel scroll. Verify
the bundle's original HTML/CSS SHA256 against its prefetch report before
rendering. Report real geometry, scroll extents and clamping, non-dominant
raster pixels, raster SHA256 and numeric parser/stylesheet/computation/
formatting/layout/display/raster/inline-SVG issue categories. Counters and
diagnostic keys contain only fixed enumerated categories; no page source
strings, selectors, URLs from source diagnostics or arbitrary custom property
names. A missing stylesheet remains a missing stylesheet.

Actual public raster PNGs are generated and measured in ephemeral storage,
but **not uploaded** (they can contain public usernames or other identifiers).
Only numeric geometry, actual raster measurements/hashes, a content-free
SVG map of measured box geometry, and an anonymized inert semantic HTML
structure are uploaded. The map is explicitly **not an actual site
screenshot**; the sanitized structure removes original text, CSS, attributes,
URLs and scripting, so is not an original CSS layout fixture either. Original
document/style hashes in the prefetch report permit a future isolated exact
comparison only if those exact bytes can safely be obtained again. Raw
public HTML/CSS is never uploaded. Controlled synthetic fixture can retain
its actual screenshots; no personal data exists there.

A report can establish real static parser/geometry/paint evidence or an
explicitly blank/incomplete outcome. It cannot establish visual correctness
relative to Chrome, live website support, interactions or media. A site's
layout can differ significantly because of intentionally omitted dependencies.
Treat the identified unsupported/missing categories and geometry as inputs
for future targeted standard behavior tests, not as a site-specific patch or
claim of correct rendering.
