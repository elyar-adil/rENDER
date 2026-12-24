//! Manual CI document-shell probe only. No media, subresource, script, login,
//! redirects or arbitrary remote URLs. This is not a browser runtime change.
use render_net::{CancelToken, FetchConfig, FetchRequest, FetchResponse, HttpTransport, Url};
use std::{env, fs, path::PathBuf, time::Duration};

const MAX_DOCUMENT: usize = 4 * 1024 * 1024;
const ACCEPT: &str = "text/html,application/xhtml+xml;q=0.9";
const ROUTES: &[(&str, &str)] = &[
    ("youtube", "https://www.youtube.com/"),
    ("x", "https://x.com/"),
    ("bilibili", "https://www.bilibili.com/"),
    ("zhihu", "https://www.zhihu.com/"),
    ("chatgpt", "https://chatgpt.com/"),
];

fn field(name: &str, value: impl std::fmt::Display) {
    let value: String = value
        .to_string()
        .chars()
        .filter(|c| !c.is_control())
        .take(500)
        .collect();
    println!("{name}\t{value}");
}

fn response_fields(prefix: &str, response: &FetchResponse) {
    field(&format!("{prefix}_status"), response.status.as_u16());
    field(&format!("{prefix}_bytes"), response.body.len());
    if let Some(content_type) = &response.content_type {
        field(&format!("{prefix}_type"), &content_type.media_type);
        if let Some(charset) = &content_type.charset {
            field(&format!("{prefix}_charset"), charset);
        }
    }
    // Never retain Set-Cookie, query strings, login tokens or response bodies
    // for denials. A redirect is an observation, not permission to follow it.
    if let Some(location) = response
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("location"))
        && let Ok(raw) = std::str::from_utf8(&location.value)
        && let Ok(target) = response.final_url.join(raw)
    {
        field(
            &format!("{prefix}_redirect_origin"),
            target.origin().ascii_serialization(),
        );
        let p = target.path().to_ascii_lowercase();
        let category = if p.contains("login") || p.contains("sign-in") || p.contains("signin") {
            "login"
        } else if p.contains("consent") {
            "consent"
        } else if p.contains("challenge") || p.contains("captcha") {
            "challenge"
        } else {
            "other"
        };
        field(&format!("{prefix}_redirect_category"), category);
    }
}

fn is_html(response: &FetchResponse) -> bool {
    response
        .content_type
        .as_ref()
        .is_some_and(|c| matches!(c.media_type.as_str(), "text/html" | "application/xhtml+xml"))
}

fn explicit_denial(response: &FetchResponse) -> bool {
    response.headers.iter().any(|header| {
        header.name.eq_ignore_ascii_case("www-authenticate")
            || (header.name.eq_ignore_ascii_case("cf-mitigated")
                && std::str::from_utf8(&header.value)
                    .is_ok_and(|v| v.trim().eq_ignore_ascii_case("challenge")))
    })
}

fn attachment(response: &FetchResponse) -> bool {
    response.headers.iter().any(|header| {
        header.name.eq_ignore_ascii_case("content-disposition")
            && std::str::from_utf8(&header.value)
                .is_ok_and(|v| v.trim().to_ascii_lowercase().starts_with("attachment"))
    })
}

fn status_class(response: &FetchResponse) -> &'static str {
    match response.status.as_u16() {
        401 | 403 | 407 | 429 | 451 => "access_denied",
        300..=399 => "redirect_not_followed",
        400..=599 => "http_error",
        _ => "unexpected_status",
    }
}

fn run() -> Result<(), String> {
    let args: Vec<_> = env::args().skip(1).collect();
    let (route, output) = match args.as_slice() {
        [id, path] => {
            let (_, url) = ROUTES.iter().find(|(name, _)| *name == id)
                .ok_or("route must be one of the five fixed public shell IDs")?;
            (Url::parse(url).map_err(|e| e.to_string())?, PathBuf::from(path))
        }
        [flag, url, path] if flag == "--fixture" => {
            let url = Url::parse(url).map_err(|e| e.to_string())?;
            if url.scheme() != "http" || url.host_str() != Some("127.0.0.1")
                || !url.username().is_empty() || url.password().is_some()
                || url.query().is_some() || url.fragment().is_some()
            {
                return Err("fixture must be an explicit loopback HTTP URL without credentials or query".into());
            }
            (url, PathBuf::from(path))
        }
        _ => return Err("usage: public_document_probe ROUTE BODY_PATH (or --fixture http://127.0.0.1:PORT/PATH BODY_PATH)".into()),
    };
    // Real rENDER network transport follows the runner's ordinary proxy
    // policy. No explicit proxy, custom UA, cookies, credentials or retries.
    let config = FetchConfig {
        redirect_limit: 0,
        max_body_bytes: MAX_DOCUMENT,
        timeout: Duration::from_secs(12),
        connect_timeout: Duration::from_secs(5),
        response_timeout: Some(Duration::from_secs(8)),
        body_idle_timeout: Some(Duration::from_secs(5)),
        ..FetchConfig::default()
    };
    let transport = HttpTransport::new(config);
    let head = match transport.fetch(
        &FetchRequest::head(route.clone()).with_accept(ACCEPT),
        &CancelToken::default(),
    ) {
        Ok(response) => response,
        Err(error) => {
            field("outcome", "head_network_error");
            field("phase", error.phase().map_or("unknown", |p| p.as_str()));
            field("error", error);
            return Ok(());
        }
    };
    response_fields("head", &head);
    if explicit_denial(&head) {
        field("outcome", "access_denied");
        return Ok(());
    }
    if head.status.as_u16() != 200 {
        field("outcome", status_class(&head));
        return Ok(());
    }
    if !is_html(&head) || attachment(&head) {
        field("outcome", "head_not_html");
        return Ok(());
    }
    if let Some(size) = head
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-length"))
        .and_then(|h| std::str::from_utf8(&h.value).ok())
        .and_then(|s| s.parse::<usize>().ok())
        && size > MAX_DOCUMENT
    {
        field("outcome", "head_document_too_large");
        return Ok(());
    }
    // Exactly one GET of the same public HTML URL after HEAD established it
    // as a successful document response. No redirects or subresources.
    let result = match transport.fetch(
        &FetchRequest::get(route).with_accept(ACCEPT),
        &CancelToken::default(),
    ) {
        Ok(response) => response,
        Err(error) => {
            field("outcome", "get_network_error");
            field("phase", error.phase().map_or("unknown", |p| p.as_str()));
            field("error", error);
            return Ok(());
        }
    };
    response_fields("get", &result);
    if explicit_denial(&result) {
        field("outcome", "access_denied");
        return Ok(());
    }
    if result.status.as_u16() != 200 {
        field("outcome", status_class(&result));
        return Ok(());
    }
    if !is_html(&result) || attachment(&result) {
        field("outcome", "get_not_html");
        return Ok(());
    }
    if result.body.is_empty() {
        field("outcome", "empty_document");
        return Ok(());
    }
    // Body is only a temporary input to a strict static projection; no raw
    // HTML/headers or cookies are included in public smoke artifacts.
    fs::write(output, result.body).map_err(|e| e.to_string())?;
    field("outcome", "html_document_received");
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            field("outcome", "probe_error");
            field("error", error);
            std::process::ExitCode::FAILURE
        }
    }
}
