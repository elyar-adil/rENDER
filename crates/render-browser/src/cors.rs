//! Cross-origin rules for page-initiated requests (`fetch()` and XHR).
//!
//! A page reaches another origin only through the CORS protocol (Fetch
//! standard, section 3.2 and 4.8). This module holds the protocol's decisions
//! as functions over headers, so they can be tested without a network. The
//! shell applies them: it sends a preflight before a request that is not
//! simple, refuses a response the page's origin may not read, and exposes only
//! the response headers the page may see.
//!
//! Desktop and headless use the same policy, including for responses after
//! redirects. Transport follows redirects before exposing the recorded hops.
//! Redirect preflight and origin tainting are still incomplete.

use render_core::js::{FetchCredentials, FetchOutcome, PendingFetch};
use render_net::FetchResponse;
use render_net::{ByteRange, FetchRequest, Header, HttpMethod, Url};

/// What a page's promise rejects with when CORS refuses a response.
pub const BLOCKED_MESSAGE: &str = "network: blocked by the CORS policy";

/// Request headers that pages cannot set (Fetch standard, section 2.2.2). They
/// are dropped rather than sent, so a page cannot attach its own cookies or
/// spoof the origin it is running in.
fn is_forbidden_request_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if name.starts_with("proxy-") || name.starts_with("sec-") {
        return true;
    }
    matches!(
        name.as_str(),
        "accept-charset"
            | "accept-encoding"
            | "access-control-request-headers"
            | "access-control-request-method"
            | "connection"
            | "content-length"
            | "cookie"
            | "cookie2"
            | "date"
            | "dnt"
            | "expect"
            | "host"
            | "keep-alive"
            | "origin"
            | "referer"
            | "set-cookie"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "via"
    )
}

/// The request headers a page may send, in the order it set them.
fn author_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| !is_forbidden_request_header(name))
        .cloned()
        .collect()
}

/// Whether `request` leaves the page's origin. An opaque origin, such as a
/// `file:` document, is never the same origin as anything, including itself.
fn is_cross_origin(page: &Url, request: &Url) -> bool {
    page.origin() != request.origin()
}

/// The page's origin as the `Origin` header writes it. An opaque origin is
/// `null`.
fn page_origin(page: &Url) -> String {
    page.origin().ascii_serialization()
}

fn referer(page: &Url, target: &Url) -> Option<String> {
    if !matches!(page.scheme(), "http" | "https")
        || !matches!(target.scheme(), "http" | "https")
        || (page.scheme() == "https" && target.scheme() == "http")
    {
        return None;
    }
    if is_cross_origin(page, target) {
        return Some(format!("{}/", page_origin(page)));
    }
    let mut url = page.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    Some(url.to_string())
}

fn is_simple(method: HttpMethod, unsafe_names: &[String]) -> bool {
    matches!(
        method,
        HttpMethod::Get | HttpMethod::Head | HttpMethod::Post
    ) && unsafe_names.is_empty()
}

// Fetch, "CORS-safelisted request-header". Single range requests allow
// streaming media to read byte intervals without an extra round trip.
fn is_safelisted_request_header(name: &str, value: &str) -> bool {
    if value.len() > 128 {
        return false;
    }
    let unsafe_byte =
        |b: u8| (b < 0x20 && b != b'\t') || b == 0x7f || b"\"():<>?@[\\]{}".contains(&b);
    match name.to_ascii_lowercase().as_str() {
        "accept" => !value.bytes().any(unsafe_byte),
        "accept-language" | "content-language" => value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" *,-.;=".contains(&b)),
        "content-type" => {
            !value.bytes().any(unsafe_byte)
                && matches!(
                    media_type(value).as_str(),
                    "text/plain" | "multipart/form-data" | "application/x-www-form-urlencoded"
                )
        }
        "range" => simple_range(value),
        _ => false,
    }
}

fn simple_range(value: &str) -> bool {
    let Some((unit, range)) = value.split_once('=') else {
        return false;
    };
    let Some((start, end)) = range.split_once('-') else {
        return false;
    };
    if !unit.eq_ignore_ascii_case("bytes")
        || start.is_empty()
        || !start.bytes().chain(end.bytes()).all(|b| b.is_ascii_digit())
    {
        return false;
    }
    // Decimal positions may exceed the platform integer width.
    let a = start.trim_start_matches('0');
    let b = end.trim_start_matches('0');
    end.is_empty() || (a.len(), a) <= (b.len(), b)
}

fn media_type(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// The lowercase names of the headers that make a request non-simple, sorted and
/// without duplicates. They are the `Access-Control-Request-Headers` value.
fn preflight_header_names(headers: &[(String, String)]) -> Vec<String> {
    let total = headers
        .iter()
        .filter(|(k, v)| is_safelisted_request_header(k, v))
        .map(|(_, v)| v.len())
        .sum::<usize>();
    let mut names: Vec<String> = headers
        .iter()
        .filter(|(name, value)| total > 1024 || !is_safelisted_request_header(name, value))
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The preflight for a cross-origin request that is not simple (Fetch standard,
/// section 4.8). It asks the target whether the origin, method and headers are
/// allowed, and carries no cookies and no body.
fn preflight_request(
    url: &Url,
    origin: &str,
    method: HttpMethod,
    names: &[String],
) -> FetchRequest {
    let mut request = FetchRequest::new(HttpMethod::Options, url.clone())
        .with_header("Origin", origin)
        .with_header("Access-Control-Request-Method", method.as_str());
    if !names.is_empty() {
        request = request.with_header("Access-Control-Request-Headers", names.join(","));
    }
    request
}

/// Whether a preflight response lets the actual request go ahead.
fn preflight_allows(
    status: u16,
    headers: &[Header],
    origin: &str,
    method: HttpMethod,
    unsafe_names: &[String],
    include: bool,
) -> bool {
    if !(200..300).contains(&status) || !allows_origin(headers, origin, include) {
        return false;
    }
    let method_allowed = matches!(
        method,
        HttpMethod::Get | HttpMethod::Head | HttpMethod::Post
    ) || list_allows(
        headers,
        "access-control-allow-methods",
        method.as_str(),
        false,
        !include,
    );
    method_allowed
        && unsafe_names.iter().all(|name| {
            list_allows(
                headers,
                "access-control-allow-headers",
                name,
                true,
                !include && name != "authorization",
            )
        })
}

fn allows_origin(headers: &[Header], origin: &str, include: bool) -> bool {
    let single_value = |name: &str| {
        let mut values = headers
            .iter()
            .filter(|header| header.name.eq_ignore_ascii_case(name));
        let first = std::str::from_utf8(&values.next()?.value)
            .ok()?
            .trim_matches([' ', '\t']);
        values.next().is_none().then_some(first)
    };
    match single_value("access-control-allow-origin") {
        Some("*") => !include,
        Some(value) if value == origin => {
            !include || single_value("access-control-allow-credentials") == Some("true")
        }
        _ => false,
    }
}

/// The response headers a page may read. A same-origin response exposes all of
/// its headers. A cross-origin one exposes the CORS-safelisted set, plus what
/// `Access-Control-Expose-Headers` names.
fn exposed_headers(headers: &[Header], cross_origin: bool, include: bool) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|header| {
            !header.name.eq_ignore_ascii_case("set-cookie")
                && !header.name.eq_ignore_ascii_case("set-cookie2")
        })
        .filter(|header| {
            !cross_origin
                || is_safelisted_response_header(&header.name)
                || list_allows(
                    headers,
                    "access-control-expose-headers",
                    &header.name,
                    true,
                    !include,
                )
        })
        .map(|header| {
            (
                header.name.clone(),
                String::from_utf8_lossy(&header.value).into_owned(),
            )
        })
        .collect()
}

fn is_safelisted_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cache-control"
            | "content-language"
            | "content-length"
            | "content-type"
            | "expires"
            | "last-modified"
            | "pragma"
    )
}

fn list_allows(
    headers: &[Header],
    list_name: &str,
    item: &str,
    case_insensitive: bool,
    wildcard: bool,
) -> bool {
    headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case(list_name))
        .any(|h| {
            String::from_utf8_lossy(&h.value)
                .split(',')
                .map(str::trim)
                .any(|candidate| {
                    (wildcard && candidate == "*")
                        || if case_insensitive {
                            candidate.eq_ignore_ascii_case(item)
                        } else {
                            candidate == item
                        }
                })
        })
}

/// Child networking is opt-in per committed document. Until the engine can
/// enforce frame-src/default-src and other CSP directives, protected pages
/// must not gain new network-backed child browsing contexts.
#[must_use]
pub fn allows_nested_network(response: &FetchResponse) -> bool {
    response.status.is_success()
        && matches!(response.final_url.scheme(), "http" | "https")
        && !response
            .headers
            .iter()
            .any(|header| header.name.eq_ignore_ascii_case("content-security-policy"))
}

/// One document's policy for a page-initiated transfer.
pub struct Policy {
    origin: String,
    credentials: FetchCredentials,
    inline_media: bool,
    media: bool,
    unsafe_names: Vec<String>,
    /// Internal child frame loads are same-origin, nonredirected until a
    /// real `WindowProxy` and redirected document base are implemented.
    nested_url: Option<Url>,
}

pub struct Transfer {
    pub policy: Policy,
    pub actual: FetchRequest,
    pub preflight: Option<FetchRequest>,
}

impl Transfer {
    /// Build requests without attaching ambient credentials to OPTIONS.
    ///
    /// # Errors
    /// Reject malformed URLs and unsupported methods.
    pub fn prepare(
        page: &Url,
        pending: &PendingFetch,
        media: bool,
        decorate: impl FnOnce(FetchRequest) -> FetchRequest,
    ) -> Result<Self, String> {
        let url =
            Url::parse(&pending.url).map_err(|_| "network: invalid request URL".to_owned())?;
        let method =
            HttpMethod::from_wire(&pending.method).ok_or("network: invalid request method")?;
        let inline_media = media && url.scheme() == "data";
        let cross = !inline_media && is_cross_origin(page, &url);
        let origin = page_origin(page);
        let headers = author_headers(&pending.headers);
        let unsafe_names = if cross {
            preflight_header_names(&headers)
        } else {
            Vec::new()
        };
        let preflight = (cross && !is_simple(method, &unsafe_names))
            .then(|| preflight_request(&url, &origin, method, &unsafe_names));
        let mut actual = FetchRequest::new(method, url.clone()).with_accept("*/*");
        for (name, value) in headers {
            if media && name.eq_ignore_ascii_case("range") {
                // Only native media loads supply this bounded interval. A
                // typed range bypasses the full-entity cache and survives
                // redirects without duplicating the Range header.
                let Some((start, end)) =
                    value.strip_prefix("bytes=").and_then(|s| s.split_once('-'))
                else {
                    return Err("network: invalid media range".into());
                };
                let range = start
                    .parse::<u64>()
                    .ok()
                    .zip(end.parse::<u64>().ok())
                    .and_then(|(start, end)| ByteRange::inclusive(start, end).ok())
                    .ok_or("network: invalid media range")?;
                actual = actual.with_byte_range(range);
                continue;
            }
            actual = if name.eq_ignore_ascii_case("accept") {
                actual.with_accept(value)
            } else {
                actual.with_header(name, value)
            };
        }
        if let Some(body) = &pending.body {
            actual = actual.with_body(body.as_bytes().to_vec());
        }
        if let Some(value) = referer(page, &url) {
            actual = actual.with_header("Referer", value);
        }
        if cross || !matches!(method, HttpMethod::Get | HttpMethod::Head) {
            actual = actual.with_header("Origin", &origin);
        }
        let policy = Policy {
            origin,
            credentials: pending.credentials,
            unsafe_names,
            inline_media,
            media,
            nested_url: None,
        };
        if policy.use_cookies(cross) {
            actual = decorate(actual);
        }
        Ok(Self {
            policy,
            actual,
            preflight,
        })
    }

    /// Restrict a child document/classic script to its exact same-origin
    /// HTTP(S) URL. Cross-origin CORS grants do not grant DOM access to frames.
    /// # Errors
    /// Reject an invalid origin, preflight, or non-HTTP URL.
    pub fn restrict_nested(mut self) -> Result<Self, String> {
        let url = &self.actual.url;
        if self.preflight.is_some()
            || !matches!(url.scheme(), "http" | "https")
            || self.policy.origin == "null"
            || url.origin().ascii_serialization() != self.policy.origin
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(BLOCKED_MESSAGE.to_owned());
        }
        self.policy.nested_url = Some(url.clone());
        // This conservative nested context cannot safely follow redirects yet.
        // Reject *before* the next network request, not merely before exposing
        // the final body to JavaScript. The shared transport remains reusable.
        self.actual = self.actual.without_redirects();
        Ok(self)
    }
}

/// Limit an asynchronous child module graph to the child origin. A caller
/// applies this to the entry URL and to *every* discovered dependency before
/// handing it to the shared transport. Top-level module requests are unchanged.
///
/// # Errors
///
/// Returns a blocked-request error if the nested target is not an exact
/// same-origin HTTP(S) URL without credentials.
pub fn restrict_nested_module_request(
    request: FetchRequest,
    origin: Option<&str>,
) -> Result<FetchRequest, String> {
    let Some(origin) = origin else {
        return Ok(request);
    };
    let url = &request.url;
    if !matches!(url.scheme(), "http" | "https")
        || url.origin().ascii_serialization() != origin
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(BLOCKED_MESSAGE.to_owned());
    }
    Ok(request.without_redirects())
}

/// A nested JS module must remain the requested same-origin resource and
/// declare a JavaScript MIME type; no foreign response or redirect is exposed.
/// A normal top-level module follows its existing graph policy.
#[must_use]
pub fn nested_module_response_permitted(
    request: &FetchRequest,
    response: &FetchResponse,
    origin: Option<&str>,
) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    if request.follow_redirects
        || !response.redirects.is_empty()
        || response.redirect_chain.len() > 1
        || response.final_url.origin().ascii_serialization() != origin
    {
        return false;
    }
    let mut requested = request.url.clone();
    let mut final_url = response.final_url.clone();
    requested.set_fragment(None);
    final_url.set_fragment(None);
    if requested != final_url {
        return false;
    }
    let mut saw_type = false;
    for header in &response.headers {
        if !header.name.eq_ignore_ascii_case("content-type") {
            continue;
        }
        let Ok(value) = std::str::from_utf8(&header.value) else {
            return false;
        };
        let mime = value
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            mime.as_str(),
            "text/javascript"
                | "application/javascript"
                | "text/ecmascript"
                | "application/ecmascript"
                | "application/x-javascript"
                | "application/x-ecmascript"
                | "text/javascript1.0"
                | "text/javascript1.1"
                | "text/javascript1.2"
                | "text/javascript1.3"
                | "text/javascript1.4"
                | "text/javascript1.5"
                | "text/jscript"
                | "text/livescript"
                | "text/x-javascript"
                | "text/x-ecmascript"
        ) {
            return false;
        }
        saw_type = true;
    }
    saw_type
}

impl Policy {
    fn use_cookies(&self, cross: bool) -> bool {
        !self.inline_media
            && (self.credentials == FetchCredentials::Include
                || (!cross && self.credentials == FetchCredentials::SameOrigin))
    }

    #[must_use]
    pub fn permits(&self, preflight: &FetchResponse, actual: &FetchRequest) -> bool {
        preflight.redirects.is_empty()
            && preflight_allows(
                preflight.status.as_u16(),
                &preflight.headers,
                &self.origin,
                actual.method,
                &self.unsafe_names,
                self.credentials == FetchCredentials::Include,
            )
    }

    /// Filter each recorded response, preserving cookie order and never
    /// exposing Set-Cookie through fetch or XHR response headers.
    ///
    /// # Errors
    /// A cross-origin hop must grant access to the requesting document.
    pub fn finish(
        &self,
        response: FetchResponse,
        mut set_cookie: impl FnMut(&Url, &str),
    ) -> Result<FetchOutcome, String> {
        if let Some(expected) = &self.nested_url
            && (!response.redirects.is_empty()
                || response.final_url != *expected
                || (300..400).contains(&response.status.as_u16()))
        {
            return Err(BLOCKED_MESSAGE.to_owned());
        }
        let include = self.credentials == FetchCredentials::Include;
        let mut cross = false;
        for (url, headers) in response
            .redirects
            .iter()
            .map(|r| (&r.url, &r.headers))
            .chain(std::iter::once((&response.final_url, &response.headers)))
        {
            cross |= !self.inline_media
                && (self.origin == "null" || url.origin().ascii_serialization() != self.origin);
            if self.use_cookies(cross) {
                for h in headers {
                    if h.name.eq_ignore_ascii_case("set-cookie")
                        && let Ok(v) = std::str::from_utf8(&h.value)
                    {
                        set_cookie(url, v);
                    }
                }
            }
            if cross && !allows_origin(headers, &self.origin, include) {
                return Err(BLOCKED_MESSAGE.to_owned());
            }
        }
        let headers = if self.media {
            // Internal media consumers need byte offsets and validators,
            // including when a CORS-authorized server does not expose them
            // to script. No response headers are forwarded to page code.
            response
                .headers
                .iter()
                .filter(|header| {
                    matches!(
                        header.name.to_ascii_lowercase().as_str(),
                        "content-range" | "etag" | "last-modified"
                    )
                })
                .map(|header| {
                    (
                        header.name.clone(),
                        String::from_utf8_lossy(&header.value).into_owned(),
                    )
                })
                .collect()
        } else {
            exposed_headers(&response.headers, cross, include)
        };
        Ok(FetchOutcome {
            status: response.status.as_u16(),
            status_text: String::new(),
            headers,
            body: response.body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, value: &str) -> Header {
        Header {
            name: name.to_owned(),
            value: value.as_bytes().to_vec(),
        }
    }

    fn pairs(values: &[(&str, &str)]) -> Vec<(String, String)> {
        values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn byte_ranges_and_header_values_follow_fetch_safelisting() {
        for range in ["bytes=0-", "bytes=100-150", "BYTES=05-5", "bytes=1-0004"] {
            assert!(is_safelisted_request_header("Range", range), "{range}");
        }
        for range in [
            "bytes=-1",
            "bytes=-",
            "bytes=2-1",
            "bytes=1-2,4-5",
            "bytes= 0-1",
            "bytes=1-2-",
            "bytes=0 -",
            "points=0-2",
        ] {
            assert!(!is_safelisted_request_header("range", range), "{range}");
        }
        assert!(!is_safelisted_request_header("Accept", &"x".repeat(129)));
        assert!(!is_safelisted_request_header(
            "Content-Type",
            "text/plain; charset=\"utf-8\""
        ));
        assert!(!is_safelisted_request_header("Accept-Language", "en_US"));
        assert!(is_safelisted_request_header(
            "Accept-Language",
            "zh-CN,en;q=0.5"
        ));
        let repeated = vec![("Accept".to_owned(), "a".repeat(128)); 9];
        assert_eq!(preflight_header_names(&repeated), ["accept"]);
    }

    #[test]
    fn native_media_ranges_bypass_cache_without_changing_author_fetch_visibility() {
        let page = Url::parse("https://app.example.test/page").unwrap();
        let request = PendingFetch {
            id: 1,
            url: "https://video.example.test/movie.mp4".into(),
            method: "GET".into(),
            headers: pairs(&[("Range", "bytes=1024-2047")]),
            body: None,
            credentials: FetchCredentials::SameOrigin,
        };
        let transfer = Transfer::prepare(&page, &request, true, |request| request).unwrap();
        assert!(transfer.preflight.is_none());
        assert_eq!(
            transfer.actual.byte_range,
            Some(ByteRange::Inclusive {
                start: 1024,
                end: 2047
            })
        );
        assert!(
            !transfer
                .actual
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("range"))
        );
        let headers = [
            header("Content-Range", "bytes 1024-2047/4096"),
            header("ETag", "opaque"),
        ];
        assert_eq!(
            exposed_headers(&headers, true, false),
            [] as [(String, String); 0]
        );
        let url = Url::parse(&request.url).unwrap();
        let mut response = FetchResponse {
            requested_url: url.clone(),
            final_url: url.clone(),
            redirect_chain: vec![url],
            redirects: vec![],
            status: render_net::HttpStatus::from_u16(206),
            headers: headers.to_vec(),
            content_type: None,
            body: vec![0; 1024],
        };
        assert_eq!(
            transfer
                .policy
                .finish(response.clone(), |_, _| {})
                .unwrap_err(),
            BLOCKED_MESSAGE
        );
        response
            .headers
            .push(header("Access-Control-Allow-Origin", "*"));
        response
            .headers
            .push(header("Set-Cookie", "not-for-script=1"));
        let native = transfer
            .policy
            .finish(response.clone(), |_, _| {
                panic!("cross-origin credentials omitted")
            })
            .unwrap();
        assert_eq!(
            native.headers,
            pairs(&[
                ("Content-Range", "bytes 1024-2047/4096"),
                ("ETag", "opaque")
            ])
        );
        let author = Transfer::prepare(&page, &request, false, |request| request).unwrap();
        assert_eq!(
            author.policy.finish(response, |_, _| {}).unwrap().headers,
            [] as [(String, String); 0]
        );
    }

    #[test]
    fn nested_document_policy_does_not_treat_cors_or_redirects_as_dom_origin_permission() {
        let page = Url::parse("https://app.example.test/page").unwrap();
        let mut pending = PendingFetch {
            id: 1,
            url: "https://app.example.test/child".into(),
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            credentials: FetchCredentials::SameOrigin,
        };
        let origin = Url::parse(&pending.url).unwrap();
        let mut response = FetchResponse {
            requested_url: origin.clone(),
            final_url: origin.clone(),
            redirect_chain: vec![origin.clone()],
            redirects: Vec::new(),
            status: render_net::HttpStatus::from_u16(200),
            headers: vec![header("Content-Type", "text/html")],
            content_type: None,
            body: b"<p>child</p>".to_vec(),
        };
        assert!(allows_nested_network(&response));
        let transfer = Transfer::prepare(&page, &pending, false, |request| request)
            .unwrap()
            .restrict_nested()
            .unwrap();
        assert!(!transfer.actual.follow_redirects);
        assert_eq!(
            transfer
                .policy
                .finish(response.clone(), |_, _| {})
                .unwrap()
                .body,
            b"<p>child</p>"
        );
        let mut unfollowed = response.clone();
        unfollowed.status = render_net::HttpStatus::from_u16(302);
        assert_eq!(
            transfer.policy.finish(unfollowed, |_, _| {}).unwrap_err(),
            BLOCKED_MESSAGE
        );
        response.final_url = Url::parse("https://app.example.test/redirected").unwrap();
        assert_eq!(
            transfer
                .policy
                .finish(response.clone(), |_, _| {})
                .unwrap_err(),
            BLOCKED_MESSAGE
        );
        response.final_url = Url::parse("https://other.example.test/secret").unwrap();
        response
            .headers
            .push(header("Access-Control-Allow-Origin", "*"));
        assert_eq!(
            transfer
                .policy
                .finish(response.clone(), |_, _| {})
                .unwrap_err(),
            BLOCKED_MESSAGE
        );
        pending.url = response.final_url.to_string();
        assert!(
            Transfer::prepare(&page, &pending, false, |request| request)
                .unwrap()
                .restrict_nested()
                .is_err()
        );
        response
            .headers
            .push(header("Content-Security-Policy", "frame-src 'none'"));
        assert!(!allows_nested_network(&response));
    }

    #[test]
    fn credentialed_preflight_and_exposure_require_explicit_permission() {
        let origin = "https://app.example.test";
        let mut headers = vec![
            header("Access-Control-Allow-Origin", origin),
            header("Access-Control-Allow-Credentials", "true"),
            header("Access-Control-Allow-Headers", "*"),
            header("Access-Control-Expose-Headers", "*"),
            header("X-Detail", "extra"),
            header("Set-Cookie", "a=1"),
        ];
        let request = ["x-detail".to_owned()];
        assert!(!preflight_allows(
            204,
            &headers,
            origin,
            HttpMethod::Get,
            &request,
            true
        ));
        assert_eq!(
            exposed_headers(&headers, true, true),
            [] as [(String, String); 0]
        );
        assert!(
            !exposed_headers(&headers, true, false)
                .iter()
                .any(|(k, _)| k == "Set-Cookie")
        );
        headers.push(header("Access-Control-Allow-Headers", "X-Detail"));
        assert!(preflight_allows(
            204,
            &headers,
            origin,
            HttpMethod::Get,
            &request,
            true
        ));
        headers.push(header("Access-Control-Allow-Origin", origin));
        assert!(!allows_origin(&headers, origin, true));
    }

    #[test]
    fn omitted_credentials_skip_cookie_decoration_and_referrer_downgrades() {
        let page = Url::parse("https://example.test/page#anchor").unwrap();
        let request = PendingFetch {
            id: 0,
            url: "https://example.test/resource".into(),
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            credentials: FetchCredentials::Omit,
        };
        let transfer = Transfer::prepare(&page, &request, false, |_| {
            panic!("unexpected cookie access")
        })
        .unwrap();
        assert!(transfer.actual.cookie.is_none());
        assert_eq!(
            referer(&page, &Url::parse("http://example.test/").unwrap()),
            None
        );
    }

    #[test]
    fn origins_compare_by_scheme_host_and_port() {
        let page = Url::parse("https://app.example.test/home").expect("page");
        assert!(!is_cross_origin(
            &page,
            &Url::parse("https://app.example.test:443/api").expect("same")
        ));
        assert!(is_cross_origin(
            &page,
            &Url::parse("http://app.example.test/api").expect("other scheme")
        ));
        assert!(is_cross_origin(
            &page,
            &Url::parse("https://app.example.test:8443/api").expect("other port")
        ));
        assert!(is_cross_origin(
            &page,
            &Url::parse("https://api.example.test/api").expect("other host")
        ));
        let file_page = Url::parse("file:///tmp/index.html").expect("file page");
        assert!(is_cross_origin(&file_page, &file_page));
        assert_eq!(page_origin(&file_page), "null");
    }

    #[test]
    fn only_safelisted_methods_and_headers_are_simple() {
        assert!(is_simple(HttpMethod::Get, &[]));
        assert!(is_simple(
            HttpMethod::Post,
            &preflight_header_names(&pairs(&[("Content-Type", "text/plain; charset=utf-8")]))
        ));
        assert!(is_simple(
            HttpMethod::Get,
            &preflight_header_names(&pairs(&[("Accept", "application/json")]))
        ));
        assert!(!is_simple(HttpMethod::Put, &[]));
        assert!(!is_simple(HttpMethod::Options, &[]));
        assert!(!is_simple(
            HttpMethod::Post,
            &preflight_header_names(&pairs(&[("Content-Type", "application/json")]))
        ));
        assert!(!is_simple(
            HttpMethod::Get,
            &preflight_header_names(&pairs(&[("X-Token", "t")]))
        ));
    }

    #[test]
    fn the_preflight_names_each_non_simple_header_once_in_order() {
        let url = Url::parse("https://api.example.test/items").expect("url");
        let headers = pairs(&[
            ("X-Token", "t"),
            ("content-type", "application/json"),
            ("x-token", "again"),
            ("Accept", "*/*"),
        ]);
        let preflight = preflight_request(
            &url,
            "https://app.example.test",
            HttpMethod::Put,
            &preflight_header_names(&headers),
        );
        assert_eq!(preflight.method, HttpMethod::Options);
        assert!(preflight.body.is_none());
        assert_eq!(preflight.cookie, None);
        let names = preflight
            .headers
            .iter()
            .find(|(name, _)| name == "Access-Control-Request-Headers")
            .map(|(_, value)| value.as_str());
        assert_eq!(names, Some("content-type,x-token"));
    }

    #[test]
    fn a_preflight_must_allow_the_origin_method_and_headers() {
        let origin = "https://app.example.test";
        let headers = pairs(&[("X-Token", "t")]);
        let allowed = [
            header("Access-Control-Allow-Origin", origin),
            header("Access-Control-Allow-Methods", "GET, PUT"),
            header("Access-Control-Allow-Headers", "X-Token"),
        ];
        assert!(preflight_allows(
            204,
            &allowed,
            origin,
            HttpMethod::Put,
            &preflight_header_names(&headers),
            false
        ));

        assert!(!preflight_allows(
            204,
            &[header("Access-Control-Allow-Origin", "https://evil.test")],
            origin,
            HttpMethod::Put,
            &preflight_header_names(&headers),
            false
        ));
        assert!(!preflight_allows(
            403,
            &allowed,
            origin,
            HttpMethod::Put,
            &preflight_header_names(&headers),
            false
        ));
        assert!(!preflight_allows(
            204,
            &[
                header("Access-Control-Allow-Origin", origin),
                header("Access-Control-Allow-Methods", "GET"),
                header("Access-Control-Allow-Headers", "X-Token"),
            ],
            origin,
            HttpMethod::Put,
            &preflight_header_names(&headers),
            false
        ));
        assert!(!preflight_allows(
            204,
            &[
                header("Access-Control-Allow-Origin", origin),
                header("Access-Control-Allow-Methods", "PUT"),
            ],
            origin,
            HttpMethod::Put,
            &preflight_header_names(&headers),
            false
        ));
    }

    #[test]
    fn a_wildcard_allows_headers_but_never_authorization() {
        let origin = "https://app.example.test";
        let wildcard = [
            header("Access-Control-Allow-Origin", "*"),
            header("Access-Control-Allow-Methods", "*"),
            header("Access-Control-Allow-Headers", "*"),
        ];
        assert!(preflight_allows(
            200,
            &wildcard,
            origin,
            HttpMethod::Delete,
            &preflight_header_names(&pairs(&[("X-Token", "t")])),
            false
        ));
        assert!(!preflight_allows(
            200,
            &wildcard,
            origin,
            HttpMethod::Delete,
            &preflight_header_names(&pairs(&[("Authorization", "Bearer t")])),
            false
        ));
    }

    #[test]
    fn a_response_names_exactly_one_allowed_origin() {
        let origin = "https://app.example.test";
        assert!(allows_origin(
            &[header("Access-Control-Allow-Origin", origin)],
            origin,
            false
        ));
        assert!(allows_origin(
            &[header("access-control-allow-origin", "*")],
            origin,
            false
        ));
        assert!(!allows_origin(&[], origin, false));
        assert!(!allows_origin(
            &[header("Access-Control-Allow-Origin", "https://evil.test")],
            origin,
            false
        ));
        assert!(!allows_origin(
            &[
                header("Access-Control-Allow-Origin", origin),
                header("Access-Control-Allow-Origin", origin),
            ],
            origin,
            false
        ));
        assert!(!allows_origin(
            &[header("Access-Control-Allow-Origin", "null")],
            origin,
            false
        ));
    }

    #[test]
    fn a_cross_origin_page_reads_only_the_safelisted_and_exposed_headers() {
        let headers = [
            header("Content-Type", "application/json"),
            header("Set-Cookie", "session=stolen"),
            header("X-Request-Id", "abc"),
            header("Access-Control-Expose-Headers", "X-Request-Id"),
        ];
        let cross: Vec<String> = exposed_headers(&headers, true, false)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(cross, ["Content-Type", "X-Request-Id"]);

        let same: Vec<String> = exposed_headers(&headers, false, false)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert!(!same.iter().any(|n| n == "Set-Cookie"));
        assert_eq!(same.len(), headers.len() - 1);
    }

    #[test]
    fn a_credentialed_cors_response_needs_allow_credentials() {
        let origin = "https://www.jd.com";
        let allowed = [
            header("Access-Control-Allow-Origin", origin),
            header("Access-Control-Allow-Credentials", "true"),
        ];
        assert!(allows_origin(&allowed, origin, true));
        let wildcard = [
            header("Access-Control-Allow-Origin", "*"),
            header("Access-Control-Allow-Credentials", "true"),
        ];
        assert!(!allows_origin(&wildcard, origin, true));
        let missing = [header("Access-Control-Allow-Origin", origin)];
        assert!(!allows_origin(&missing, origin, true));
    }

    #[test]
    fn referer_is_full_for_same_origin_and_origin_only_cross_origin() {
        let page = Url::parse("https://www.jd.com/search?q=1#frag").expect("page URL");
        assert_eq!(
            referer(
                &page,
                &Url::parse("https://www.jd.com/item").expect("same-origin URL")
            )
            .as_deref(),
            Some("https://www.jd.com/search?q=1")
        );
        assert_eq!(
            referer(
                &page,
                &Url::parse("https://api.m.jd.com/api").expect("cross-origin URL")
            )
            .as_deref(),
            Some("https://www.jd.com/")
        );
    }

    #[test]
    fn a_page_cannot_set_the_headers_the_standard_forbids() {
        let sent = author_headers(&pairs(&[
            ("Cookie", "session=attacker"),
            ("Origin", "https://bank.example.test"),
            ("Host", "bank.example.test"),
            ("Sec-Fetch-Site", "same-origin"),
            ("Proxy-Authorization", "x"),
            ("X-Token", "t"),
        ]));
        assert_eq!(sent, pairs(&[("X-Token", "t")]));
    }
}
