# Bounded real public document-shell smoke

Manual workflow `public-site-shell-smoke.yml` records a network and static
document shell from five fixed public HTTPS roots: YouTube, X, Bilibili,
Zhihu and ChatGPT. It uses the real rENDER `render-net` HTTP transport and
`render-headless` offscreen renderer, not curl or a different browser. This
is a diagnostic, **not full site compatibility**, because the current
headless engine does not expose a safe no-media/network-resource policy for
arbitrary remote script execution.

- A fresh isolated profile/environment per route. GitHub checkout does not
  persist credentials; subprocesses receive only minimal runtime env and
  normal proxy settings. If a credentialed proxy is present, stop rather
  than remove it or bypass it. There are no account credentials, auth
  requests, sign-ins, custom user agents, CAPTCHA solutions, clicks or retries.
- The test-only Rust example first performs exactly one HEAD on the fixed
  public root with HTML Accept and real render-net transport. Explicit
  denials, network errors, non-HTML, redirects (including login/consent),
  or oversized bodies stop; no redirect is followed. Only a successful
  HEAD identifying an HTML document permits a single GET of that same URL.
  Transfer and process time limits bound work. No media, script, styles,
  images, iframe, font or third-party resource requests are made.
- Raw public HTML is temporary, not uploaded. A conservative Python parser
  removes scripts, CSS, URLs, media, hidden/active elements and all
  original attributes; it retains bounded textual and semantic structure
  only. Explicit access/CAPTCHA/login walls are recorded and not rendered.
- The resulting offline static projection is opened in the real
  render-headless pipeline. Its PNG is **not a full-fidelity live-site
  screenshot**: no remote styles, JS, links, images, playback, auth or
  interaction. The verifier requires zero external stylesheet, page fetch,
  image, font, script and navigation counts, and a nonblank actual rendered PNG (dimensions and contrasting pixel counts).
  A successful document plus a static image says nothing about SPA,
  JavaScript, codec, scrolling, authenticated or general browser support.
- The report distinguishes network/connect/status, explicit access denial,
  untouched redirect, non-HTML, empty/client-only shell, static render
  failure and actual static shell rendered. A successful workflow means
  diagnostic collection completed, not that the five sites work.
- Controlled loopback tests use the real transport and headless binaries,
  assert HEAD/GET only and prove redirects, denial and audio Content-Type
  stop before GET. They also verify that source tags cannot trigger an
  external subresource request. The synthetic audio Content-Type fixture
  returns no audio bytes. It is never used for actual media playback.

Run on a normal GitHub-hosted Linux runner only via the manual workflow.
The runner's legitimate network may still deny or block a site. Preserve
that result; never use a proxy override or a different route to evade it.
Actual network and static renderer diagnostics are in the
`public-document-shell-smoke` artifact, scoped to this synthetic unauthenticated
fixture and public document roots.
