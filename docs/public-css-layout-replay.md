# Public original CSS layout replay (limited diagnostic)

This workflow runs manually or only when its own exact workflow file changes on master.
It is a second diagnostic after the static semantic
shell smoke. It addresses a different question: **given the original public
HTML and a bounded capture of its actual inline/linked author CSS, how does
rENDER's static layout and painting differ from a Chromium reference?**

It is not a claim of live site compatibility. A site that requires JavaScript,
authenticated content, remote images, webfonts, API requests, media, or
additional resources can be blank or look substantially different from its
normal website. Report that as incomplete or unsupported, not as a rendering
pass. This workflow never retrieves or plays protected music/audio/video.

## Capture boundary

- Fixed public document roots: YouTube, X, Bilibili, Zhihu, ChatGPT. No URL
  inputs, account, credentials, cookies or arbitrary dynamic requests.
- A normal, truthful diagnostic HTTP client with ordinary verified TLS and
  ambient runner proxy policy; unsupported/credentialed proxies fail closed.
  The original static-shell run exercised rENDER's own transport; the next
  stage uses a stateless standard-library capture adapter because the current
  HTTP/2 path receives body frames before a caller can enforce a MIME gate.
  The adapter is not a test of native rENDER transport.
- Manual root-only redirects, at most two, within that site's explicitly
  listed HTTPS hostnames; no redirects through auth/challenge paths, custom
  port, query string, fragment, or third party. A HEAD 405 (method unavailable)
  may be followed by a single ordinary GET only; status, headers and MIME
  are validated before any GET body is consumed. Access-denial, challenge,
  login wall, and unsafe redirect stop the route, no retries.
- The only subsequent requests are directly linked `rel=stylesheet` entries
  with allowlisted exact HTTPS hosts, constrained public path prefixes and
  explicit .css extension, no query, token, fragment or credentials. No
  stylesheets from other origins or redirected assets. The cross-organizational
  exact static hosts can be verified from official service documentation:
  [OpenAI network allowlist](https://help.openai.com/en/articles/9247338-network-recommendations-for-chatgpt-errors-on-web-and-apps)
  and [X help](https://help.x.com/en/using-x/x-videos) (X ownership of twimg.com;
  this does not authorize media requests). Unlisted CDN resources are not
  requested. In particular the Bilibili allowlist does not guess external
  CDN hosts. 4 MiB document, 1 MiB/stylesheet, 6 MiB aggregate, 12 attempted
  stylesheets, bounded request time and body idle/deadline.
- Explicit status/MIME/header checks reject unexpected content, redirects,
  ranges, downloads, unsupported encodings and auth/challenge responses
  before reading their bodies. HTML source screening stops explicit access
  walls or meta refresh. Scripts and media are never requested as subresources.
  Raw document/style bytes exist only in a temporary capture directory, not
  the uploaded artifacts.

## Replay boundary

The workflow builds a separate diagnostic Rust example using the real
`Document::parse_with_scripting(false)`, the browser's actual stylesheet
planner/response application, and ordinary static layout, paint and
system-font rendering. It does not construct a session, JavaScript runtime,
HTTP transport, webfont installer, media or image fetcher. Its only source
inputs are the trusted manifest and predetermined, bounded HTML/CSS bundle
filenames. Missing CSS receives an explicit offline failure, not a fake sheet.

Chromium runs with scripting disabled and its process sandbox enabled inside
a non-root Docker container with no network interface except loopback, no
external route, read-only root, no capabilities, no privilege escalation,
only the exact local bundle (read-only for public tests), executable and
output directory mounted. No user profiles or host credentials are mounted.
Original relevant CSP/CORS/CORP response headers are retained in the temp bundle, not weakened or invented; the additional deny policy is always enforced. The official Playwright Chromium seccomp profile is checksum-pinned and the
browser sandbox is not disabled on failure. Chromium's route handler fulfills
only the one exact initial document and vetted stylesheet URL map from the
same bytes supplied to rENDER; other requests abort. CSP denies scripts,
media, images, fonts, connections, frames, workers, form submission and
objects including embedded data/blob media. Only styles from the captured URL
map and inline style blocks/attributes participate. No original JS runs;
trusted DevTools instrumentation measures geometry and scroll. If the
sandbox or controlled two-engine gate fails, the workflow does not contact
any public site. Local synthetic policy tests alone do not establish sandbox
availability; this is a native CI requirement.

## Measurements and outputs

For each available source bundle compare desktop 1180×780 and narrow 430×932
CSS pixel viewports, DPR 1, identical container system fonts, initial and
requested 500px scroll. rENDER and Chromium each clamp to their real extent.
Report actual scroll origin/extent, geometry from ordered element paths and
tag identity (avoid pairing nonmatching parser nodes), unmatched boxes, top
20 largest geometry deltas, fragment-count/direct-text-fragment mismatches
(a line-wrap proxy, not exact line breaking), viewport-overlap delta and
out-of-viewport horizontal boxes. Actual pixels compare RGB differences over
8 per channel and mean absolute per-channel difference, with SHA256 for all
screenshots. Font-selection/rendering and UA defaults can contribute to pixel
differences; unsupported CSS, blocked assets, distinct browser engines and
intentionally missing JS and distinct original CSP/CORS enforcement can explain differences. Viewport overlap is not
nested clipping correctness; review actual raster differences to diagnose
clipping. Pixel equality is never presumed.

The result artifacts contain numerical provenance, route status, selected
stylesheet hashes/counts, source tag counts, limited geometry deltas and
actual screenshots only. No raw HTML/CSS, page script, content/source stack
trace, cookies or account data. The workflow's success means comparison data
was collected, not that sites are supported.

Run the workflow manually or on a reviewed change to its own exact workflow
file on master; the controlled fixture gate must pass before public requests.
Unrelated source or documentation changes never trigger capture. No retry of a blocked route and no alternative path to a site that
denies this diagnostic. Follow-up work should add genuine browser transport
destination and pre-body policy before any real-site JS dependency replay.
