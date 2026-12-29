//! Browser-level loading policy for external author stylesheets.
//!
//! This module deliberately does not own a [`render_net::NetworkWorker`]. The
//! browser event loop can submit [`StylesheetFetchPlan::requests`] as one
//! ordered batch and later pass the results to [`apply_stylesheet_batch`].

use encoding_rs::{Encoding, UTF_8};
use render_core::css::stylesheet::parse_stylesheet;
use render_core::document::{
    AuthorStyleSource, Document, DocumentDiagnosticCode, DocumentLimits, ExternalStyleSheetKey,
    ExternalStyleSheets,
};
use render_core::dom::{DomRevision, NodeId};
use render_core::font_face::parse_font_faces;
use render_net::{FetchRequest, FetchResponse, FetchResult, Url};

/// `Accept` value used for stylesheet requests.
pub const CSS_ACCEPT: &str = "text/css,*/*;q=0.1";

/// One eligible external stylesheet request, in DOM source order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StylesheetFetch {
    pub source_order: usize,
    pub key: ExternalStyleSheetKey,
    pub request: FetchRequest,
}

/// A pure, revision-bound description of the stylesheet network work to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StylesheetFetchPlan {
    pub revision: DomRevision,
    pub resources: Vec<StylesheetFetch>,
    pub diagnostics: Vec<StylesheetResourceDiagnostic>,
}

impl StylesheetFetchPlan {
    /// Clones the ordered requests for [`render_net::NetworkWorker::submit_batch`].
    #[must_use]
    pub fn requests(&self) -> Vec<FetchRequest> {
        self.resources
            .iter()
            .map(|resource| resource.request.clone())
            .collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StylesheetDiagnosticSeverity {
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StylesheetDiagnosticCode {
    Discovery(DocumentDiagnosticCode),
    StalePlan,
    MissingBatchResult,
    ExtraBatchResult,
    /// A slot present in the re-planned snapshot whose URL was not part of
    /// the in-flight batch; it stays pending for the next discovery cycle.
    PendingFetch,
    Transport,
    UnexpectedResponseUrl,
    HttpStatus,
    MissingContentType,
    UnsupportedContentType,
    UnsupportedCharset,
    DecodeReplacement,
    CssSyntax,
}

/// A planning, transfer, decoding, or parsing problem tied to a stylesheet
/// slot whenever that identity is available.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StylesheetResourceDiagnostic {
    pub owner: Option<NodeId>,
    pub source_order: Option<usize>,
    pub requested_url: Option<Url>,
    pub severity: StylesheetDiagnosticSeverity,
    pub code: StylesheetDiagnosticCode,
    pub message: String,
}

/// Metadata for a stylesheet successfully decoded, parsed, and injected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedStylesheet {
    pub source_order: usize,
    pub key: ExternalStyleSheetKey,
    pub final_url: Url,
    pub encoding: String,
    pub byte_len: usize,
    pub parser_diagnostic_count: usize,
}

/// Result of applying an ordered network batch to a fetch plan.
#[derive(Clone, Debug)]
pub struct StylesheetBatchApplication {
    pub revision: DomRevision,
    pub style_sheets: ExternalStyleSheets,
    /// Slots whose stylesheet was decoded, parsed, and injected. Each one fires
    /// `load` at its owner element once the frame carrying it becomes current.
    pub loaded: Vec<LoadedStylesheet>,
    /// Slots whose stylesheet transfer or decode failed. Each one fires
    /// `error` at its owner element. Kept apart from `diagnostics` because a
    /// diagnostic may describe a slot that was never requested or is still
    /// pending, and only a completed failed request fires the event.
    pub failed: Vec<ExternalStyleSheetKey>,
    pub diagnostics: Vec<StylesheetResourceDiagnostic>,
}

/// Discovers eligible external author stylesheets and creates their ordered
/// GET requests without performing I/O.
#[must_use]
pub fn plan_external_style_sheets(
    document: &Document,
    base_url: &Url,
    limits: DocumentLimits,
) -> StylesheetFetchPlan {
    let discovery = document.discover_author_style_slots(base_url, limits);
    let diagnostics = discovery
        .diagnostics
        .iter()
        .map(|diagnostic| {
            let slot = diagnostic
                .node
                .and_then(|owner| discovery.slots.iter().find(|slot| slot.owner == owner));
            StylesheetResourceDiagnostic {
                owner: diagnostic.node,
                source_order: slot.map(|slot| slot.source_order),
                requested_url: slot.and_then(slot_url).cloned(),
                severity: discovery_severity(diagnostic.code),
                code: StylesheetDiagnosticCode::Discovery(diagnostic.code),
                message: diagnostic.message.clone(),
            }
        })
        .collect::<Vec<_>>();
    let mut resources = discovery
        .slots
        .iter()
        .filter(|slot| slot.eligibility.is_eligible())
        .filter_map(|slot| {
            let AuthorStyleSource::External {
                resolved_url: Some(requested_url),
                ..
            } = &slot.source
            else {
                return None;
            };
            let key = ExternalStyleSheetKey::new(slot.owner, requested_url.clone());
            Some(StylesheetFetch {
                source_order: slot.source_order,
                key,
                request: FetchRequest::get(requested_url.clone()).with_accept(CSS_ACCEPT),
            })
        })
        .collect::<Vec<_>>();

    // Discovery is already ordered; retain a defensive sort so this adapter's
    // public ordering contract does not depend on that implementation detail.
    resources.sort_by_key(|resource| resource.source_order);
    StylesheetFetchPlan {
        revision: discovery.revision,
        resources,
        diagnostics,
    }
}

/// Validates and applies an ordered `render-net` batch to a stylesheet plan.
///
/// A plan is rejected as a whole if the DOM revision changed while its
/// requests were pending. Individual failed responses do not prevent other
/// source-order slots from being injected.
#[must_use]
pub fn apply_stylesheet_batch(
    document: &Document,
    plan: &StylesheetFetchPlan,
    results: Vec<FetchResult>,
) -> StylesheetBatchApplication {
    apply_stylesheet_batch_prepared(
        document,
        plan,
        results,
        &crate::pipeline::PreparedResources::default(),
    )
}

/// Apply in source order, adopting any work completed during the transfer.
#[must_use]
pub fn apply_stylesheet_batch_prepared(
    document: &Document,
    plan: &StylesheetFetchPlan,
    results: Vec<FetchResult>,
    prepared: &crate::pipeline::PreparedResources,
) -> StylesheetBatchApplication {
    let mut application = StylesheetBatchApplication {
        revision: plan.revision,
        style_sheets: ExternalStyleSheets::default(),
        loaded: Vec::new(),
        failed: Vec::new(),
        diagnostics: plan.diagnostics.clone(),
    };

    let current_revision = document.dom().revision();
    if current_revision != plan.revision {
        application.diagnostics.push(StylesheetResourceDiagnostic {
            owner: None,
            source_order: None,
            requested_url: None,
            severity: StylesheetDiagnosticSeverity::Error,
            code: StylesheetDiagnosticCode::StalePlan,
            message: format!(
                "stylesheet plan targets DOM revision {}, but the document is at revision {}",
                plan.revision.as_u64(),
                current_revision.as_u64()
            ),
        });
        application
            .failed
            .extend(plan.resources.iter().map(|resource| resource.key.clone()));
        return application;
    }

    let result_count = results.len();
    for (resource, result) in plan.resources.iter().zip(results) {
        match result {
            Ok(response) => apply_response(resource, response, &mut application, prepared),
            Err(error) => {
                application.failed.push(resource.key.clone());
                application.diagnostics.push(resource_diagnostic(
                    resource,
                    StylesheetDiagnosticSeverity::Error,
                    StylesheetDiagnosticCode::Transport,
                    format!("stylesheet transfer failed: {error}"),
                ));
            }
        }
    }

    for resource in plan.resources.iter().skip(result_count) {
        application.failed.push(resource.key.clone());
        application.diagnostics.push(resource_diagnostic(
            resource,
            StylesheetDiagnosticSeverity::Error,
            StylesheetDiagnosticCode::MissingBatchResult,
            "ordered stylesheet batch did not return a result for this request".to_owned(),
        ));
    }
    if result_count > plan.resources.len() {
        application.diagnostics.push(StylesheetResourceDiagnostic {
            owner: None,
            source_order: None,
            requested_url: None,
            severity: StylesheetDiagnosticSeverity::Error,
            code: StylesheetDiagnosticCode::ExtraBatchResult,
            message: format!(
                "ordered stylesheet batch returned {} extra result(s)",
                result_count - plan.resources.len()
            ),
        });
    }

    application
}

/// Applies batch results that were fetched for an earlier plan revision to a
/// plan freshly built from the current snapshot.
///
/// Page scripts mutate the DOM while stylesheets are in flight, so the fresh
/// snapshot can contain slots the departed batch never requested and can have
/// dropped links the batch did request. Results are therefore matched to
/// slots by requested URL instead of by index: a matched result applies to
/// the current slot (re-keyed to the current owner), a slot without a match
/// stays pending for the next discovery cycle, and a result whose link
/// disappeared is dropped.
#[must_use]
pub fn apply_stylesheet_batch_rematched(
    plan: &StylesheetFetchPlan,
    fetched_for: &StylesheetFetchPlan,
    results: Vec<FetchResult>,
) -> StylesheetBatchApplication {
    apply_stylesheet_batch_rematched_prepared(
        plan,
        fetched_for,
        results,
        &crate::pipeline::PreparedResources::default(),
    )
}

/// Apply in source order, adopting any work completed during the transfer.
#[must_use]
pub fn apply_stylesheet_batch_rematched_prepared(
    plan: &StylesheetFetchPlan,
    fetched_for: &StylesheetFetchPlan,
    results: Vec<FetchResult>,
    prepared: &crate::pipeline::PreparedResources,
) -> StylesheetBatchApplication {
    let mut application = StylesheetBatchApplication {
        revision: plan.revision,
        style_sheets: ExternalStyleSheets::default(),
        loaded: Vec::new(),
        failed: Vec::new(),
        diagnostics: plan.diagnostics.clone(),
    };

    // A pending result is identified by the response URL when the transfer
    // succeeded, and by the slot URL it was requested for when it failed
    // (transport errors carry no URL of their own).
    let mut pending: Vec<(Option<Url>, Option<FetchResult>)> = results
        .into_iter()
        .enumerate()
        .map(|(index, result)| {
            let url = match &result {
                Ok(response) => Some(response.requested_url.clone()),
                Err(_) => fetched_for
                    .resources
                    .get(index)
                    .map(|resource| resource.key.requested_url.clone()),
            };
            (url, Some(result))
        })
        .collect();

    for resource in &plan.resources {
        let matched = pending.iter().position(|(url, result)| {
            result.is_some() && url.as_ref() == Some(&resource.key.requested_url)
        });
        match matched.and_then(|index| pending[index].1.take()) {
            Some(result) => match result {
                Ok(response) => apply_response(resource, response, &mut application, prepared),
                Err(error) => {
                    application.failed.push(resource.key.clone());
                    application.diagnostics.push(resource_diagnostic(
                        resource,
                        StylesheetDiagnosticSeverity::Error,
                        StylesheetDiagnosticCode::Transport,
                        format!("stylesheet transfer failed: {error}"),
                    ));
                }
            },
            None => application.diagnostics.push(StylesheetResourceDiagnostic {
                owner: Some(resource.key.owner),
                source_order: Some(resource.source_order),
                requested_url: Some(resource.key.requested_url.clone()),
                severity: StylesheetDiagnosticSeverity::Warning,
                code: StylesheetDiagnosticCode::PendingFetch,
                message:
                    "stylesheet was discovered after its batch departed; fetching on the next cycle"
                        .to_owned(),
            }),
        }
    }

    application
}

fn apply_response(
    resource: &StylesheetFetch,
    response: FetchResponse,
    application: &mut StylesheetBatchApplication,
    prepared: &crate::pipeline::PreparedResources,
) {
    if response.requested_url != resource.key.requested_url {
        application.failed.push(resource.key.clone());
        application.diagnostics.push(resource_diagnostic(
            resource,
            StylesheetDiagnosticSeverity::Error,
            StylesheetDiagnosticCode::UnexpectedResponseUrl,
            format!(
                "batch response was for {}, expected {}",
                response.requested_url, resource.key.requested_url
            ),
        ));
        return;
    }
    if !response.status.is_success() {
        application.failed.push(resource.key.clone());
        application.diagnostics.push(resource_diagnostic(
            resource,
            StylesheetDiagnosticSeverity::Error,
            StylesheetDiagnosticCode::HttpStatus,
            format!(
                "stylesheet server returned HTTP status {}",
                response.status.as_u16()
            ),
        ));
        return;
    }

    match response.content_type.as_ref() {
        Some(content_type) if !content_type.media_type.eq_ignore_ascii_case("text/css") => {
            application.failed.push(resource.key.clone());
            application.diagnostics.push(resource_diagnostic(
                resource,
                StylesheetDiagnosticSeverity::Error,
                StylesheetDiagnosticCode::UnsupportedContentType,
                format!(
                    "stylesheet response has unsupported content type '{}'",
                    content_type.media_type
                ),
            ));
            return;
        }
        None => application.diagnostics.push(resource_diagnostic(
            resource,
            StylesheetDiagnosticSeverity::Warning,
            StylesheetDiagnosticCode::MissingContentType,
            "stylesheet response omitted Content-Type; interpreting its bytes as CSS".to_owned(),
        )),
        Some(_) => {}
    }

    let parsed = prepared
        .take_css(&response)
        .unwrap_or_else(|| parse_response(&response));
    for issue in parsed.issues {
        application.diagnostics.push(resource_diagnostic(
            resource,
            StylesheetDiagnosticSeverity::Warning,
            issue.code,
            issue.message,
        ));
    }
    let parser_diagnostic_count = parsed.sheet.diagnostics.len();
    let final_url = response.final_url;
    application.style_sheets.insert_parsed_with_base(
        resource.key.clone(),
        parsed.sheet,
        parsed.faces,
        final_url.clone(),
    );
    application.loaded.push(LoadedStylesheet {
        source_order: resource.source_order,
        key: resource.key.clone(),
        final_url,
        encoding: parsed.encoding,
        byte_len: response.body.len(),
        parser_diagnostic_count,
    });
}

pub(crate) struct ParsedCss {
    sheet: render_core::css::stylesheet::StyleSheet,
    faces: render_core::font_face::FontFaceSheet,
    encoding: String,
    issues: Vec<DecodeIssue>,
}

impl ParsedCss {
    /// Preview only fully prepared, bounded, font-independent sheets. The
    /// canonical resource consumer still owns the original parsed product.
    pub(crate) fn copy_preview_into(
        &self,
        key: ExternalStyleSheetKey,
        output: &mut ExternalStyleSheets,
    ) -> Option<()> {
        if !self.faces.rules().is_empty() || self.sheet.rules.len() > 512 {
            return None;
        }
        let base = key.requested_url.clone();
        output.insert_parsed_with_base(key, self.sheet.clone(), self.faces.clone(), base);
        Some(())
    }
}

pub(crate) fn parse_response(response: &FetchResponse) -> ParsedCss {
    let transport_charset = response
        .content_type
        .as_ref()
        .and_then(|content_type| content_type.charset.as_deref());
    let decoded = decode_css_bytes(&response.body, transport_charset);
    let mut issues = decoded.issues;
    let mut sheet = parse_stylesheet(&decoded.text);
    absolutize_background_urls(&mut sheet, &response.final_url);
    for diagnostic in &sheet.diagnostics {
        issues.push(DecodeIssue {
            code: StylesheetDiagnosticCode::CssSyntax,
            message: format!(
                "CSS parse diagnostic at {}:{}: {}",
                diagnostic.line, diagnostic.column, diagnostic.message
            ),
        });
    }
    let (faces, problems) = parse_font_faces(&decoded.text);
    for problem in problems {
        issues.push(DecodeIssue {
            code: StylesheetDiagnosticCode::CssSyntax,
            message: format!("@font-face diagnostic at {problem}"),
        });
    }
    ParsedCss {
        sheet,
        faces,
        encoding: decoded.encoding.name().to_owned(),
        issues,
    }
}

fn absolutize_background_urls(
    sheet: &mut render_core::css::stylesheet::StyleSheet,
    base_url: &Url,
) {
    for rule in &mut sheet.rules {
        for declaration in &mut rule.declarations {
            if declaration.name.eq_ignore_ascii_case("background-image")
                || declaration.name.eq_ignore_ascii_case("background")
            {
                declaration.value = absolutize_css_urls(&declaration.value, base_url);
            }
        }
    }
}

fn absolutize_css_urls(value: &str, base_url: &Url) -> String {
    let lower = value.to_ascii_lowercase();
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;
    while let Some((start, open)) = find_css_url_function(&lower, cursor) {
        output.push_str(&value[cursor..start]);
        let content_start = open + 1;
        let Some(end) = find_css_url_end(value, content_start) else {
            output.push_str(&value[start..]);
            return output;
        };
        let reference = value[content_start..end].trim();
        let reference = reference
            .strip_prefix('"')
            .and_then(|reference| reference.strip_suffix('"'))
            .or_else(|| {
                reference
                    .strip_prefix('\'')
                    .and_then(|reference| reference.strip_suffix('\''))
            })
            .unwrap_or(reference);
        if !reference.trim().is_empty()
            && let Ok(url) = base_url.join(reference)
        {
            output.push_str("url(\"");
            output.push_str(url.as_str());
            output.push_str("\")");
        } else {
            output.push_str(&value[start..=end]);
        }
        cursor = end + 1;
    }
    output.push_str(&value[cursor..]);
    output
}

fn find_css_url_function(value: &str, from: usize) -> Option<(usize, usize)> {
    let mut cursor = from;
    while let Some(relative_start) = value[cursor..].find("url") {
        let start = cursor + relative_start;
        let mut open = start + 3;
        while value
            .as_bytes()
            .get(open)
            .is_some_and(u8::is_ascii_whitespace)
        {
            open += 1;
        }
        let valid_start = start == 0
            || value
                .as_bytes()
                .get(start - 1)
                .is_some_and(|byte| !byte.is_ascii_alphanumeric() && *byte != b'-');
        if value.as_bytes().get(open) == Some(&b'(') && valid_start {
            return Some((start, open));
        }
        cursor = start + 3;
    }
    None
}

fn find_css_url_end(value: &str, from: usize) -> Option<usize> {
    let mut quote = None;
    let mut escaped = false;
    for (offset, byte) in value.as_bytes().iter().copied().enumerate().skip(from) {
        if escaped {
            escaped = false;
            continue;
        }
        if byte == b'\\' {
            escaped = true;
            continue;
        }
        if let Some(expected) = quote {
            if byte == expected {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
        } else if byte == b')' {
            return Some(offset);
        }
    }
    None
}

fn slot_url(slot: &render_core::document::AuthorStyleSlot) -> Option<&Url> {
    match &slot.source {
        AuthorStyleSource::External { resolved_url, .. } => resolved_url.as_ref(),
        AuthorStyleSource::Embedded => None,
    }
}

const fn discovery_severity(code: DocumentDiagnosticCode) -> StylesheetDiagnosticSeverity {
    match code {
        DocumentDiagnosticCode::ExternalStyleSheetUnresolved
        | DocumentDiagnosticCode::StyleDiscoveryNodeLimit
        | DocumentDiagnosticCode::AuthorStyleSlotLimit
        | DocumentDiagnosticCode::ExternalStyleSheetLimit
        | DocumentDiagnosticCode::ExternalStyleSheetUrlBytesLimit => {
            StylesheetDiagnosticSeverity::Error
        }
        DocumentDiagnosticCode::ExternalStyleSheetUnsupported
        | DocumentDiagnosticCode::InlineStyleUnsupported
        | DocumentDiagnosticCode::MediaQueryUnsupported
        | DocumentDiagnosticCode::NonCssStyleType
        | DocumentDiagnosticCode::QuirksModeUnsupported
        | DocumentDiagnosticCode::EmbeddedStyleLimit
        | DocumentDiagnosticCode::EmbeddedStyleBytesLimit
        | DocumentDiagnosticCode::FontFaceProblem => StylesheetDiagnosticSeverity::Warning,
    }
}

fn resource_diagnostic(
    resource: &StylesheetFetch,
    severity: StylesheetDiagnosticSeverity,
    code: StylesheetDiagnosticCode,
    message: String,
) -> StylesheetResourceDiagnostic {
    StylesheetResourceDiagnostic {
        owner: Some(resource.key.owner),
        source_order: Some(resource.source_order),
        requested_url: Some(resource.key.requested_url.clone()),
        severity,
        code,
        message,
    }
}

struct DecodedCss {
    text: String,
    encoding: &'static Encoding,
    issues: Vec<DecodeIssue>,
}

struct DecodeIssue {
    code: StylesheetDiagnosticCode,
    message: String,
}

fn decode_css_bytes(bytes: &[u8], transport_charset: Option<&str>) -> DecodedCss {
    let (encoding, offset, mut issues) = if let Some((encoding, bom_len)) = Encoding::for_bom(bytes)
    {
        (encoding, bom_len, Vec::new())
    } else if let Some(label) = transport_charset {
        encoding_for_label(label, "HTTP charset")
    } else if let Some(label) = css_charset_label(bytes) {
        encoding_for_label(label, "@charset")
    } else {
        (UTF_8, 0, Vec::new())
    };

    let (text, had_errors) = encoding.decode_without_bom_handling(&bytes[offset..]);
    if had_errors {
        issues.push(DecodeIssue {
            code: StylesheetDiagnosticCode::DecodeReplacement,
            message: format!(
                "stylesheet contained malformed {} bytes; invalid sequences were replaced",
                encoding.name()
            ),
        });
    }
    DecodedCss {
        text: text.into_owned(),
        encoding,
        issues,
    }
}

fn encoding_for_label(label: &str, source: &str) -> (&'static Encoding, usize, Vec<DecodeIssue>) {
    if let Some(encoding) = Encoding::for_label(label.trim().as_bytes()) {
        return (encoding, 0, Vec::new());
    }
    (
        UTF_8,
        0,
        vec![DecodeIssue {
            code: StylesheetDiagnosticCode::UnsupportedCharset,
            message: format!("unsupported {source} label '{label}'; falling back to UTF-8"),
        }],
    )
}

fn css_charset_label(bytes: &[u8]) -> Option<&str> {
    const PREFIX: &[u8] = b"@charset \"";
    let declaration = bytes.get(..bytes.len().min(1_024))?;
    let tail = declaration.strip_prefix(PREFIX)?;
    let quote = tail.iter().position(|byte| *byte == b'\"')?;
    if tail.get(quote + 1) != Some(&b';') {
        return None;
    }
    std::str::from_utf8(&tail[..quote]).ok()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    use encoding_rs::SHIFT_JIS;
    use render_core::document::{Document, DocumentLimits};
    use render_net::{BatchOptions, CancelToken, FetchConfig, FetchError, HttpTransport, Url};

    use super::{
        CSS_ACCEPT, StylesheetDiagnosticCode, absolutize_css_urls, apply_stylesheet_batch,
        apply_stylesheet_batch_rematched, decode_css_bytes, plan_external_style_sheets,
    };

    #[test]
    fn planning_keeps_only_eligible_external_slots_in_source_order() {
        let document = Document::parse(
            "<style>p { color: red }</style>\
             <link rel=stylesheet href='../css/a.css?theme=1'>\
             <link rel=stylesheet href=print.css media=print>\
             <link rel=stylesheet href=plain.css type=text/plain>\
             <link rel=stylesheet href='https://cdn.example/x.css'>",
        );
        let base = Url::parse("https://example.test/pages/deep/index.html").expect("base URL");

        let plan = plan_external_style_sheets(&document, &base, DocumentLimits::default());

        assert_eq!(plan.revision, document.dom().revision());
        assert_eq!(
            plan.resources
                .iter()
                .map(|resource| resource.source_order)
                .collect::<Vec<_>>(),
            vec![1, 4]
        );
        assert_eq!(
            plan.resources[0].request.url.as_str(),
            "https://example.test/pages/css/a.css?theme=1"
        );
        assert_eq!(
            plan.resources[1].request.url.as_str(),
            "https://cdn.example/x.css"
        );
        assert_eq!(
            plan.resources[0].request.accept.as_deref(),
            Some(CSS_ACCEPT)
        );
        assert!(
            plan.diagnostics.iter().any(|diagnostic| matches!(
                diagnostic.code,
                StylesheetDiagnosticCode::Discovery(_)
            ))
        );
    }

    #[test]
    fn ordered_network_batch_decodes_parses_and_injects_stylesheets() {
        let (base, server) = serve(2, |path| match path {
            "/styles/legacy.css" => {
                let (bytes, _, _) = SHIFT_JIS.encode(".日本 { color: red }");
                response("200 OK", Some("text/css; charset=shift_jis"), &bytes)
            }
            "/styles/modern.css" => response(
                "200 OK",
                Some("text/css; charset=utf-8"),
                b"p { color: blue }",
            ),
            _ => response("404 Not Found", Some("text/css"), b""),
        });
        let document = Document::parse(
            "<link rel=stylesheet href=styles/legacy.css>\
             <style>p { color: green }</style>\
             <link rel=stylesheet href=styles/modern.css>",
        );
        let plan = plan_external_style_sheets(&document, &base, DocumentLimits::default());
        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });

        let results = transport.fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        let application = apply_stylesheet_batch(&document, &plan, results);
        server.join().expect("server thread");

        assert_eq!(application.style_sheets.len(), 2);
        assert_eq!(
            application
                .loaded
                .iter()
                .map(|loaded| loaded.source_order)
                .collect::<Vec<_>>(),
            vec![0, 2]
        );
        assert_eq!(application.loaded[0].encoding, "Shift_JIS");
        assert_eq!(application.diagnostics, []);
        for resource in &plan.resources {
            assert!(application.style_sheets.get(&resource.key).is_some());
        }
    }

    #[test]
    fn failed_and_missing_batch_entries_are_diagnosed_without_hiding_successes() {
        let (base, server) = serve(1, |_| response("200 OK", None, b"p { color: red }"));
        let document =
            Document::parse("<link rel=stylesheet href=one.css><link rel=stylesheet href=two.css>");
        let plan = plan_external_style_sheets(&document, &base, DocumentLimits::default());
        let transport = HttpTransport::new(FetchConfig::default());
        let success = transport.fetch(&plan.resources[0].request, &CancelToken::default());
        server.join().expect("server thread");

        let application = apply_stylesheet_batch(&document, &plan, vec![success]);

        assert_eq!(application.style_sheets.len(), 1);
        assert!(
            application.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == StylesheetDiagnosticCode::MissingContentType
            })
        );
        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == StylesheetDiagnosticCode::MissingBatchResult
                && diagnostic.source_order == Some(1)
        }));

        let transport_failure = apply_stylesheet_batch(
            &document,
            &plan,
            vec![Err(FetchError::Timeout), Err(FetchError::Dns)],
        );
        assert_eq!(
            transport_failure
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == StylesheetDiagnosticCode::Transport)
                .count(),
            2
        );
        assert_eq!(
            transport_failure
                .failed
                .iter()
                .map(|key| key.owner)
                .collect::<Vec<_>>(),
            plan.resources
                .iter()
                .map(|resource| resource.key.owner)
                .collect::<Vec<_>>(),
            "every failed transfer reports its own slot for the link error event"
        );
    }

    #[test]
    fn http_status_and_non_css_mime_failures_are_structured() {
        let (base, server) = serve(2, |path| match path {
            "/missing.css" => response("404 Not Found", Some("text/css"), b"not found"),
            "/image.css" => response("200 OK", Some("image/png"), b"not really a png"),
            _ => response("500 Internal Server Error", None, b""),
        });
        let document = Document::parse(
            "<link rel=stylesheet href=missing.css><link rel=stylesheet href=image.css>",
        );
        let plan = plan_external_style_sheets(&document, &base, DocumentLimits::default());
        let transport = HttpTransport::new(FetchConfig::default());
        let results = transport.fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );

        let application = apply_stylesheet_batch(&document, &plan, results);
        server.join().expect("server thread");

        assert!(application.style_sheets.is_empty());
        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == StylesheetDiagnosticCode::HttpStatus
                && diagnostic.source_order == Some(0)
        }));
        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == StylesheetDiagnosticCode::UnsupportedContentType
                && diagnostic.source_order == Some(1)
        }));
        assert_eq!(
            application
                .failed
                .iter()
                .map(|key| key.owner)
                .collect::<Vec<_>>(),
            plan.resources
                .iter()
                .map(|resource| resource.key.owner)
                .collect::<Vec<_>>()
        );
        assert_eq!(application.loaded, []);
    }

    #[test]
    fn stale_plan_is_rejected_before_any_result_is_applied() {
        let mut document = Document::parse("<link rel=stylesheet href=old.css>");
        let base = Url::parse("https://example.test/index.html").expect("base URL");
        let plan = plan_external_style_sheets(&document, &base, DocumentLimits::default());
        document
            .dom_mut()
            .set_attribute(plan.resources[0].key.owner, "href", "new.css")
            .expect("retarget link");

        let application = apply_stylesheet_batch(&document, &plan, vec![Err(FetchError::Timeout)]);

        assert!(application.style_sheets.is_empty());
        assert_eq!(application.loaded.len(), 0);
        assert!(
            application
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == StylesheetDiagnosticCode::StalePlan })
        );
        assert!(
            !application
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == StylesheetDiagnosticCode::Transport })
        );
    }

    #[test]
    fn rematched_batch_applies_fetched_css_to_current_plan_slots() {
        let (base, server) = serve(1, |path| match path {
            "/styles/a.css" => response("200 OK", Some("text/css"), b"p { color: red }"),
            _ => response("404 Not Found", Some("text/css"), b""),
        });
        let mut document = Document::parse("<link rel=stylesheet href=styles/a.css>");
        let plan = plan_external_style_sheets(&document, &base, DocumentLimits::default());

        // A page script appends another stylesheet link while the batch is in
        // flight, moving the document to a new revision.
        let owner = plan.resources[0].key.owner;
        let head = document.dom().parent(owner).expect("link parent");
        let link = document.dom_mut().create_element("link");
        document
            .dom_mut()
            .set_attribute(link, "rel", "stylesheet")
            .expect("set rel");
        document
            .dom_mut()
            .set_attribute(link, "href", "styles/b.css")
            .expect("set href");
        document
            .dom_mut()
            .append_child(head, link)
            .expect("append link");
        assert_ne!(plan.revision, document.dom().revision());

        let fresh = plan_external_style_sheets(&document, &base, DocumentLimits::default());
        assert_eq!(fresh.resources.len(), 2);

        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });
        let results = transport.fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        let application = apply_stylesheet_batch_rematched(&fresh, &plan, results);
        server.join().expect("server thread");

        // The fetched CSS re-keys onto the fresh slot instead of being
        // discarded, and the appended link stays pending for the next cycle.
        assert!(
            application
                .style_sheets
                .get(&fresh.resources[0].key)
                .is_some()
        );
        assert_eq!(application.loaded.len(), 1);
        assert!(
            !application
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == StylesheetDiagnosticCode::StalePlan })
        );
        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == StylesheetDiagnosticCode::PendingFetch
                && diagnostic.requested_url.as_ref() == Some(&fresh.resources[1].key.requested_url)
        }));
    }

    #[test]
    fn rematched_batch_drops_results_whose_slot_left_the_plan() {
        let (base, server) = serve(1, |path| match path {
            "/styles/a.css" => response("200 OK", Some("text/css"), b"p { color: red }"),
            _ => response("404 Not Found", Some("text/css"), b""),
        });
        let mut document = Document::parse("<link rel=stylesheet href=styles/a.css>");
        let plan = plan_external_style_sheets(&document, &base, DocumentLimits::default());

        // The page retargets the link while the batch is in flight; the
        // fetched bytes no longer correspond to any slot in the fresh plan.
        let owner = plan.resources[0].key.owner;
        document
            .dom_mut()
            .set_attribute(owner, "href", "styles/c.css")
            .expect("retarget link");

        let fresh = plan_external_style_sheets(&document, &base, DocumentLimits::default());
        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });
        let results = transport.fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        let application = apply_stylesheet_batch_rematched(&fresh, &plan, results);
        server.join().expect("server thread");

        assert!(application.style_sheets.is_empty());
        assert_eq!(application.loaded.len(), 0);
        assert!(
            application
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == StylesheetDiagnosticCode::PendingFetch })
        );
        assert!(
            !application.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == StylesheetDiagnosticCode::ExtraBatchResult
            })
        );
        assert!(!application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == StylesheetDiagnosticCode::UnexpectedResponseUrl
        }));
    }

    #[test]
    fn rematched_batch_attributes_transport_failures_across_revisions() {
        let mut document = Document::parse("<link rel=stylesheet href=styles/a.css>");
        let base = Url::parse("https://example.test/index.html").expect("base URL");
        let plan = plan_external_style_sheets(&document, &base, DocumentLimits::default());

        // An unrelated mutation (a script appending a node) moves the
        // revision while the stylesheet slot itself stays put.
        let owner = plan.resources[0].key.owner;
        let head = document.dom().parent(owner).expect("link parent");
        let paragraph = document.dom_mut().create_element("p");
        document
            .dom_mut()
            .append_child(head, paragraph)
            .expect("append node");

        let fresh = plan_external_style_sheets(&document, &base, DocumentLimits::default());
        assert_eq!(fresh.resources.len(), 1);

        let application =
            apply_stylesheet_batch_rematched(&fresh, &plan, vec![Err(FetchError::Timeout)]);

        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == StylesheetDiagnosticCode::Transport
                && diagnostic.source_order == Some(0)
        }));
        assert!(
            !application
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == StylesheetDiagnosticCode::StalePlan })
        );
        assert!(
            !application
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == StylesheetDiagnosticCode::PendingFetch })
        );
    }

    #[test]
    fn css_decoding_honors_bom_and_reports_bad_labels_and_bytes() {
        let with_bom = decode_css_bytes(b"\xef\xbb\xbfp { color: red }", Some("shift_jis"));
        assert_eq!(with_bom.encoding.name(), "UTF-8");
        assert_eq!(with_bom.text, "p { color: red }");

        let unsupported = decode_css_bytes(b"p { color: red }", Some("x-not-an-encoding"));
        assert!(
            unsupported
                .issues
                .iter()
                .any(|issue| { issue.code == StylesheetDiagnosticCode::UnsupportedCharset })
        );

        let malformed = decode_css_bytes(b"p { content: '\xff' }", Some("utf-8"));
        assert!(
            malformed
                .issues
                .iter()
                .any(|issue| { issue.code == StylesheetDiagnosticCode::DecodeReplacement })
        );

        let (legacy_bytes, _, _) = SHIFT_JIS.encode("@charset \"shift_jis\"; .日本 {}");
        let declared = decode_css_bytes(&legacy_bytes, None);
        assert_eq!(declared.encoding.name(), "Shift_JIS");
        assert!(declared.text.contains("日本"));
    }

    #[test]
    fn css_url_references_resolve_against_the_final_stylesheet_url() {
        let base = Url::parse("https://cdn.example/assets/css/main.css").expect("base URL");
        for empty in ["url()", "url(\"\")", "url(' ')"] {
            assert_eq!(absolutize_css_urls(empty, &base), empty);
        }
        let value = "url( ../images/logo.png ) url('/icons/site.svg')";

        assert_eq!(
            absolutize_css_urls(value, &base),
            "url(\"https://cdn.example/assets/images/logo.png\") url(\"https://cdn.example/icons/site.svg\")"
        );
    }

    fn serve(
        request_count: usize,
        handler: impl Fn(&str) -> Vec<u8> + Send + 'static,
    ) -> (Url, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let handle = thread::spawn(move || {
            for _ in 0..request_count {
                let (mut stream, _) = listener.accept().expect("accept request");
                let path = request_path(&mut stream);
                stream.write_all(&handler(&path)).expect("write response");
            }
        });
        (
            Url::parse(&format!("http://{address}/index.html")).expect("server URL"),
            handle,
        )
    }

    fn request_path(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let mut bytes = [0_u8; 4_096];
        let count = stream.read(&mut bytes).expect("read request");
        let request = String::from_utf8_lossy(&bytes[..count]);
        request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_owned()
    }

    fn response(status: &str, content_type: Option<&str>, body: &[u8]) -> Vec<u8> {
        let content_type = content_type
            .map(|value| format!("Content-Type: {value}\r\n"))
            .unwrap_or_default();
        let mut response = format!(
            "HTTP/1.1 {status}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }
}
