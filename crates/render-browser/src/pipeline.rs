//! Navigation-local HTML tree construction and speculative resource work.
//! Only the final, validated response can supply a document or execute code.
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

use render_core::document::{
    Document, DocumentRenderOptions, ExternalStyleSheets, streaming_stylesheet_url,
};
use render_core::dom::{Dom, NodeId, NodeKind};
use render_core::html::{DocumentParser, HtmlDecodeOptions, HtmlEncodingSource, decode_html_bytes};
use render_core::image::{
    DecodedImage, ImageFormat, ImageLimits, decode_image, sniff_image_format,
};
use render_core::js::{CompiledScript, RuntimeLimits};
use render_core::script::{ScriptSource, streaming_script};
use render_net::{
    ContentType, CookieJar, FetchRequest, FetchResponse, FetchResult, Header, NetworkWorker,
    RequestHandle, TransferObserver, Url,
};

use crate::cache::HttpCache;
use crate::images::IMAGE_ACCEPT;
use crate::resources::{CSS_ACCEPT, ParsedCss, parse_response, plan_external_style_sheets};
use crate::scripts::SCRIPT_ACCEPT;

const MAX_EARLY: usize = 12;
const MAX_EARLY_IMAGES: usize = 3;
const MAX_PREPARED_BYTES: usize = 8 * 1024 * 1024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum Product {
    Css(Box<ParsedCss>),
    Image(ImageFormat, Box<DecodedImage>),
    Script(CompiledScript, RuntimeLimits),
}

struct Entry {
    url: Url,
    content_type: Option<ContentType>,
    bytes: Vec<u8>,
    preview_eligible: bool,
    product: Product,
}

/// Shared only by a single navigation and its apply jobs. Verify exact bytes
/// and decoding metadata before adoption, including after DOM re-planning.
#[derive(Clone, Default)]
pub struct PreparedResources(Arc<Mutex<Vec<Entry>>>);

impl std::fmt::Debug for PreparedResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedResources").finish_non_exhaustive()
    }
}

impl PreparedResources {
    fn take(
        &self,
        response: &FetchResponse,
        matches: impl Fn(&Product) -> bool,
    ) -> Option<Product> {
        let mut entries = lock(&self.0);
        let index = entries.iter().position(|item| {
            item.url == response.final_url
                && item.content_type == response.content_type
                && matches(&item.product)
                && item.bytes == response.body
        })?;
        Some(entries.swap_remove(index).product)
    }

    pub(crate) fn take_css(&self, response: &FetchResponse) -> Option<ParsedCss> {
        match self.take(response, |p| matches!(p, Product::Css(_)))? {
            Product::Css(css) => Some(*css),
            _ => None,
        }
    }

    pub(crate) fn take_image(
        &self,
        response: &FetchResponse,
        format: ImageFormat,
        limits: ImageLimits,
    ) -> Option<DecodedImage> {
        if limits != ImageLimits::default() {
            return None;
        }
        match self.take(
            response,
            |p| matches!(p, Product::Image(f, _) if *f == format),
        )? {
            Product::Image(_, image) => Some(*image),
            _ => None,
        }
    }

    pub(crate) fn take_script(
        &self,
        response: &FetchResponse,
        module: bool,
        limits: &RuntimeLimits,
    ) -> Option<CompiledScript> {
        match self.take(
            response,
            |p| matches!(p, Product::Script(c, l) if c.is_module() == module && l == limits),
        )? {
            Product::Script(script, _) => Some(script),
            _ => None,
        }
    }

    #[must_use]
    pub fn ready_counts(&self) -> (usize, usize, usize) {
        let entries = lock(&self.0);
        let css = entries
            .iter()
            .filter(|e| matches!(e.product, Product::Css(_)))
            .count();
        let images = entries
            .iter()
            .filter(|e| matches!(e.product, Product::Image(..)))
            .count();
        (css, entries.len() - css - images, images)
    }

    #[must_use]
    pub fn observer(
        &self,
        kind: ResourceKind,
        limits: RuntimeLimits,
    ) -> Option<Arc<dyn TransferObserver>> {
        if lock(&self.0).len() >= 32 {
            return None;
        }
        Some(Arc::new(Prepare {
            prepared: self.clone(),
            kind,
            limits,
        }))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceKind {
    Css,
    Script { module: bool },
    Image,
}

#[derive(Debug)]
struct Prepare {
    prepared: PreparedResources,
    kind: ResourceKind,
    limits: RuntimeLimits,
}

impl TransferObserver for Prepare {
    fn on_response(&self, response: &FetchResponse) {
        if !response.status.is_success() || response.body.len() > MAX_PREPARED_BYTES {
            return;
        }
        let product = match self.kind {
            ResourceKind::Css => {
                if response
                    .content_type
                    .as_ref()
                    .is_some_and(|t| t.media_type != "text/css")
                {
                    return;
                }
                Product::Css(Box::new(parse_response(response)))
            }
            ResourceKind::Script { module } => {
                if response
                    .content_type
                    .as_ref()
                    .is_some_and(|t| !crate::scripts::is_javascript_mime(&t.media_type))
                    && crate::scripts::nosniff(response)
                {
                    return;
                }
                let Ok(source) = std::str::from_utf8(&response.body) else {
                    return;
                };
                let compiled = if module {
                    CompiledScript::compile_module(source, &self.limits)
                } else {
                    CompiledScript::compile(source, &self.limits)
                };
                let Ok(script) = compiled else {
                    return;
                };
                Product::Script(script, self.limits)
            }
            ResourceKind::Image => {
                let Some(format) = sniff_image_format(&response.body) else {
                    return;
                };
                if format == ImageFormat::Svg {
                    return;
                }
                // Bound decoded pixels separately from transfer bytes. Large
                // images still use the regular decoder after admission.
                let limits = ImageLimits {
                    max_decoded_bytes: 4 * 1024 * 1024,
                    ..ImageLimits::default()
                };
                let Ok(image) = decode_image(&response.body, format, limits) else {
                    return;
                };
                Product::Image(format, Box::new(image))
            }
        };
        let mut entries = lock(&self.prepared.0);
        if matches!(product, Product::Image(..))
            && entries
                .iter()
                .filter(|e| matches!(e.product, Product::Image(..)))
                .count()
                >= MAX_EARLY_IMAGES
        {
            return;
        }
        if entries.len() < 32
            && entries.iter().map(|e| e.bytes.len()).sum::<usize>() + response.body.len()
                <= MAX_PREPARED_BYTES
        {
            entries.push(Entry {
                url: response.final_url.clone(),
                content_type: response.content_type.clone(),
                bytes: response.body.clone(),
                preview_eligible: response.requested_url == response.final_url
                    && response.redirects.is_empty()
                    && response.status.as_u16() == 200
                    && response
                        .content_type
                        .as_ref()
                        .is_some_and(|c| c.media_type == "text/css")
                    && !response.headers.iter().any(|h| {
                        h.name.eq_ignore_ascii_case("set-cookie")
                            || h.name.eq_ignore_ascii_case("content-security-policy")
                    }),
                product,
            });
        }
    }
}

struct Early {
    request: FetchRequest,
    handle: RequestHandle<FetchResult>,
}

/// Unclaimed transfers are cancelled when the navigation is abandoned.
#[derive(Default)]
pub struct EarlyResources {
    requests: Vec<Early>,
    pub prepared: PreparedResources,
}

impl Drop for EarlyResources {
    fn drop(&mut self) {
        for item in &self.requests {
            item.handle.cancel();
        }
    }
}

impl EarlyResources {
    pub fn claim(&mut self, request: &FetchRequest) -> Option<RequestHandle<FetchResult>> {
        let index = self.requests.iter().position(|e| e.request == *request)?;
        Some(self.requests.swap_remove(index).handle)
    }

    pub fn discard(&mut self, accept: &str) {
        self.requests.retain(|e| {
            if e.request.accept.as_deref() == Some(accept) {
                e.handle.cancel();
                false
            } else {
                true
            }
        });
    }
}

struct Discovery {
    network: NetworkWorker,
    known: HashSet<(String, Option<String>)>,
    cookies: CookieJar,
    limits: RuntimeLimits,
    base: Url,
    resources: EarlyResources,
    images: usize,
    blocked: bool,
}

impl Discovery {
    fn discover(&mut self, dom: &Dom, node: NodeId) {
        if self.blocked || self.resources.requests.len() >= MAX_EARLY {
            return;
        }
        let Some(NodeKind::Element(e)) = dom.node(node).map(render_core::dom::Node::kind) else {
            return;
        };
        let attr = |name| dom.attribute(node, name).ok().flatten();
        let (url, accept, kind) = match e.local_name.as_str() {
            "base" if attr("href").is_some() => {
                self.blocked = true;
                return;
            }
            "meta"
                if attr("http-equiv")
                    .is_some_and(|v| v.eq_ignore_ascii_case("content-security-policy")) =>
            {
                self.blocked = true;
                return;
            }
            "link" => {
                let Some(url) = streaming_stylesheet_url(node, e, &self.base) else {
                    return;
                };
                (url, CSS_ACCEPT, ResourceKind::Css)
            }
            "script" => {
                let Some(script) = streaming_script(dom, node, e, &self.base) else {
                    return;
                };
                let ScriptSource::External { resolved_url, .. } = script.source else {
                    return;
                };
                (
                    resolved_url,
                    SCRIPT_ACCEPT,
                    ResourceKind::Script {
                        module: script.module,
                    },
                )
            }
            "img"
                if self.images < MAX_EARLY_IMAGES
                    && attr("srcset").is_none()
                    && !attr("loading").is_some_and(|v| v.trim().eq_ignore_ascii_case("lazy"))
                    && !matches!(dom.parent(node).and_then(|p| dom.node(p)).map(render_core::dom::Node::kind),
                    Some(NodeKind::Element(parent)) if parent.local_name == "picture") =>
            {
                let Some(src) = attr("src")
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= ImageLimits::default().max_url_bytes)
                else {
                    return;
                };
                let Ok(url) = self.base.join(src) else {
                    return;
                };
                (url, IMAGE_ACCEPT, ResourceKind::Image)
            }
            _ => return,
        };
        if url.origin() != self.base.origin()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.as_str().len() > ImageLimits::default().max_url_bytes
        {
            return;
        }
        let request = self
            .cookies
            .decorate_request(FetchRequest::get(url.clone()).with_accept(accept));
        let mut key = url;
        key.set_fragment(None);
        if request.cookie.is_some() || !self.known.insert((key.to_string(), request.accept.clone()))
        {
            return;
        }
        let observer = self.resources.prepared.observer(kind, self.limits);
        let handle = self.network.submit_observed(request.clone(), observer);
        if kind == ResourceKind::Image {
            self.images += 1;
        }
        self.resources.requests.push(Early { request, handle });
    }
}

struct State {
    discovery: Discovery,
    parser: DocumentParser,
    consumed: usize,
    decoder: Option<encoding_rs::Decoder>,
    decoded_bytes: usize,
    stopped: bool,
    document: Option<Document>,
    source: Option<Arc<str>>,
    preview_eligible: bool,
    preview_attempt: Option<(usize, usize)>,
    preview_taken: bool,
}

/// Owns a private partial DOM. Never publishes partial data to the live page.
pub struct NavigationStream(Mutex<State>);

impl std::fmt::Debug for NavigationStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NavigationStream").finish_non_exhaustive()
    }
}

impl NavigationStream {
    #[must_use]
    pub fn new(
        base: Url,
        network: NetworkWorker,
        cookies: CookieJar,
        cache: Option<&HttpCache>,
        limits: RuntimeLimits,
    ) -> Arc<Self> {
        Arc::new(Self(Mutex::new(State {
            discovery: Discovery {
                network,
                cookies,
                base,
                limits,
                known: cache.map(HttpCache::known_resources).unwrap_or_default(),
                resources: EarlyResources::default(),
                images: 0,
                blocked: false,
            },
            parser: DocumentParser::new(true),
            consumed: 0,
            decoder: None,
            decoded_bytes: 0,
            stopped: false,
            document: None,
            source: None,
            preview_eligible: false,
            preview_attempt: None,
            preview_taken: false,
        })))
    }

    #[must_use]
    pub fn prepared(&self) -> PreparedResources {
        lock(&self.0).discovery.resources.prepared.clone()
    }

    #[must_use]
    pub fn source(&self) -> Option<Arc<str>> {
        lock(&self.0).source.clone()
    }

    /// A deliberately inert image of a safe, small streamed prefix. No
    /// scripts, network effects or live DOM/CSSOM are exposed. A failed or
    /// superseded navigation discards it without committing the prefix.
    #[must_use]
    pub fn take_preview(&self) -> Option<NavigationPreview> {
        let mut state = self.0.try_lock().ok()?;
        if state.preview_taken
            || !state.preview_eligible
            || state.stopped
            || state.discovery.blocked
            || state.document.is_some()
            || state.decoded_bytes > 128 * 1024
        {
            return None;
        }
        let prepared = state.discovery.resources.prepared.clone();
        let entries = prepared.0.try_lock().ok()?;
        let stamp = (state.decoded_bytes, entries.len());
        if state.preview_attempt == Some(stamp) {
            return None;
        }
        state.preview_attempt = Some(stamp);
        let parsed = state.parser.complete_body_prefix(1024)?;
        if !static_visible_prefix(&parsed.dom) {
            return None;
        }
        let document = Document::from_parsed(parsed);
        let url = state.discovery.base.clone();
        let plan = plan_external_style_sheets(
            &document,
            &url,
            DocumentRenderOptions::default().document_limits,
        );
        let mut sheets = ExternalStyleSheets::default();
        for resource in plan.resources {
            let entry = entries.iter().find(|entry| {
                entry.preview_eligible
                    && entry.url == resource.key.requested_url
                    && entry.bytes.len() <= 128 * 1024
                    && std::str::from_utf8(&entry.bytes)
                        .is_ok_and(|text| !text.to_ascii_lowercase().contains("@import"))
            })?;
            let Product::Css(css) = &entry.product else {
                return None;
            };
            css.copy_preview_into(resource.key, &mut sheets)?;
        }
        state.preview_taken = true;
        Some(NavigationPreview {
            document,
            url,
            sheets,
        })
    }

    pub fn finish(&self) -> (Option<Document>, EarlyResources) {
        let mut state = lock(&self.0);
        if let Some(document) = state.document.take() {
            (
                Some(document),
                std::mem::take(&mut state.discovery.resources),
            )
        } else {
            (None, EarlyResources::default())
        }
    }
}

#[derive(Clone, Debug)]
pub struct NavigationPreview {
    pub document: Document,
    pub url: Url,
    pub sheets: ExternalStyleSheets,
}

fn static_visible_prefix(dom: &Dom) -> bool {
    let mut pending = vec![(dom.document(), false)];
    let mut visible = false;
    while let Some((node, mut in_body)) = pending.pop() {
        match dom.node(node).map(render_core::dom::Node::kind) {
            Some(NodeKind::Element(element)) => {
                match element.local_name.as_str() {
                    "script" | "base" | "meta" | "iframe" | "object" | "embed" | "video"
                    | "audio" | "canvas" | "template" | "noscript" => return false,
                    "body" => in_body = true,
                    _ => {}
                }
                if element.local_name == "style" {
                    // Inline font faces/imports require a separate loading
                    // gate. Do not present an unstyled or fallback-font frame.
                    if dom.children(node).unwrap_or_default().iter().any(|child| {
                        matches!(dom.node(*child).map(render_core::dom::Node::kind),
                            Some(NodeKind::Text(text)) if text.to_ascii_lowercase().contains("@font-face")
                                || text.to_ascii_lowercase().contains("@import"))
                    }) {
                        return false;
                    }
                }
            }
            Some(NodeKind::Text(text)) if in_body && !text.trim().is_empty() => visible = true,
            _ => {}
        }
        pending.extend(
            dom.children(node)
                .unwrap_or_default()
                .iter()
                .map(|&child| (child, in_body)),
        );
    }
    visible
}

impl State {
    fn feed(&mut self, bytes: &[u8], last: bool) {
        let Some(decoder) = &mut self.decoder else {
            return;
        };
        let mut offset = 0;
        let mut buffer = [0; 16 * 1024];
        loop {
            let (result, read, written, _) =
                decoder.decode_to_utf8(&bytes[offset..], &mut buffer, last);
            offset += read;
            self.decoded_bytes += written;
            if self.decoded_bytes > 32 * 1024 * 1024 {
                self.stopped = true;
                return;
            }
            let text = std::str::from_utf8(&buffer[..written]).expect("decoder emits UTF-8");
            self.parser
                .push(text, |dom, node| self.discovery.discover(dom, node));
            if result == encoding_rs::CoderResult::InputEmpty {
                break;
            }
        }
        self.consumed += offset;
    }

    fn begin(&mut self, url: &Url, headers: &[Header], body: &[u8], last: bool) {
        let Some(content) = ContentType::from_headers(headers) else {
            return;
        };
        if content.media_type != "text/html" || url != &self.discovery.base {
            self.stopped = true;
            return;
        }
        // These headers affect subresource policy, never HTML tokenization.
        self.discovery.blocked |= headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("set-cookie")
                || h.name.eq_ignore_ascii_case("content-security-policy")
        });
        if !last && body.len() < 3 {
            return;
        }
        self.preview_eligible = !last
            && content.charset.as_deref().is_some_and(|label| {
                encoding_rs::Encoding::for_label(label.as_bytes()) == Some(encoding_rs::UTF_8)
            })
            && !headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("content-encoding"));
        let options = HtmlDecodeOptions {
            transport_encoding_label: content.charset,
            ..HtmlDecodeOptions::default()
        };
        let mut probe = &body[..body.len().min(1024)];
        if !last
            && probe.len() < 1024
            && options.transport_encoding_label.is_none()
            && encoding_rs::Encoding::for_bom(probe).is_none()
        {
            let Some(end) = probe.iter().rposition(|byte| *byte == b'>') else {
                return;
            };
            probe = &probe[..=end];
        }
        let Ok(decision) = decode_html_bytes(probe, &options) else {
            return;
        };
        if !last && probe.len() < 1024 && decision.source == HtmlEncodingSource::Fallback {
            return;
        }
        if decision.source == HtmlEncodingSource::Bom {
            self.consumed = encoding_rs::Encoding::for_bom(probe).map_or(0, |(_, len)| len);
        }
        self.decoder = Some(decision.encoding.new_decoder_without_bom_handling());
    }
}

impl TransferObserver for NavigationStream {
    fn wants_body(&self) -> bool {
        true
    }

    fn on_body(&self, url: &Url, status: u16, headers: &[Header], body: &[u8]) {
        let mut state = lock(&self.0);
        if state.stopped || status != 200 || body.len() <= state.consumed {
            return;
        }
        if state.decoder.is_none() {
            state.begin(url, headers, body, false);
        }
        if state.decoder.is_none() || state.stopped {
            return;
        }
        let offset = state.consumed;
        state.feed(&body[offset..], false);
    }

    fn on_response(&self, response: &FetchResponse) {
        let mut state = lock(&self.0);
        state.preview_eligible = false;
        if state.stopped
            || response.status.as_u16() != 200
            || !response.redirects.is_empty()
            || response.final_url != state.discovery.base
            || response.body.len() > 32 * 1024 * 1024
            || response
                .content_type
                .as_ref()
                .is_none_or(|c| c.media_type != "text/html")
        {
            return;
        }
        if state.decoder.is_none() {
            state.begin(&response.final_url, &response.headers, &response.body, true);
        }
        let Some(tail) = response.body.get(state.consumed..) else {
            return;
        };
        if state.decoder.is_none() || state.stopped {
            return;
        }
        state.feed(tail, true);
        if state.stopped {
            return;
        }
        // The canonical decode is also the desktop's original source. A
        // truncated coding, a changed sniffing decision or a retry must never
        // publish a DOM that disagrees with that source.
        let options = HtmlDecodeOptions {
            transport_encoding_label: response
                .content_type
                .as_ref()
                .and_then(|c| c.charset.clone()),
            ..HtmlDecodeOptions::default()
        };
        let Ok(decoded) = decode_html_bytes(&response.body, &options) else {
            return;
        };
        if state.parser.matches_source(&decoded.text) {
            let parser = std::mem::replace(&mut state.parser, DocumentParser::new(true));
            let output = parser.finish(|dom, node| state.discovery.discover(dom, node));
            state.document = Some(Document::from_parsed(output));
            state.source = Some(decoded.text.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render_core::html::serialize_html_fragment;
    use render_net::{FetchConfig, HttpStatus, HttpTransport, NetworkWorkerConfig};

    fn worker() -> NetworkWorker {
        NetworkWorker::start_with_config(
            HttpTransport::new(FetchConfig::default()),
            NetworkWorkerConfig {
                worker_count: 2,
                ..NetworkWorkerConfig::default()
            },
        )
        .unwrap()
    }

    fn html(body: &[u8], mime: &str) -> FetchResponse {
        let url = Url::parse("http://127.0.0.1:9/doc").unwrap();
        let headers = vec![Header {
            name: "Content-Type".into(),
            value: mime.as_bytes().to_vec(),
        }];
        FetchResponse {
            requested_url: url.clone(),
            final_url: url.clone(),
            redirect_chain: vec![url],
            redirects: Vec::new(),
            status: HttpStatus::from_u16(200),
            content_type: ContentType::from_headers(&headers),
            headers,
            body: body.to_vec(),
        }
    }

    fn stream(worker: &NetworkWorker, response: &FetchResponse) -> Arc<NavigationStream> {
        NavigationStream::new(
            response.final_url.clone(),
            worker.clone(),
            CookieJar::default(),
            None,
            RuntimeLimits::default(),
        )
    }

    #[test]
    fn byte_at_a_time_handles_bom_legacy_encodings_and_incomplete_scalars() {
        let worker = worker();
        for (body, mime, expected) in [
            (
                b"\xef\xbb\xbf<p>\xe4\xb8\xad\r\n\xe6\x96\x87".as_slice(),
                "text/html; charset=gbk",
                "中\n文",
            ),
            (
                b"<meta charset=gbk><p>\xd6\xd0\xce\xc4",
                "text/html",
                "中文",
            ),
            (b"<p>\x80", "text/html", "€"),
            (b"<p>\xe4\xb8", "text/html; charset=utf-8", "\u{fffd}"),
        ] {
            let response = html(body, mime);
            let parser = stream(&worker, &response);
            for end in 1..=body.len() {
                parser.on_body(&response.final_url, 200, &response.headers, &body[..end]);
            }
            parser.on_response(&response);
            let (doc, _) = parser.finish();
            let doc = doc.expect("streamed DOM");
            assert!(serialize_html_fragment(doc.dom(), doc.dom().document()).contains(expected));
        }
    }

    #[test]
    fn policy_headers_and_inert_or_responsive_elements_do_not_launch_requests() {
        let worker = worker();
        for header in [Some("Set-Cookie"), Some("Content-Security-Policy"), None] {
            let body: &[u8] = if header.is_some() {
                b"<link rel=stylesheet href=/sheet><script src=/code></script>"
            } else {
                b"<link rel=stylesheet media=print href=/print><script nomodule src=/legacy></script>\
                  <template><img src=/template></template><img loading=lazy src=/lazy>\
                  <img src=/small srcset='/big 2x'><picture><img src=/small></picture>\
                  <img src='https://example.invalid/pic'><base href=/other/><img src=/later>"
            };
            let mut response = html(body, "text/html; charset=utf-8");
            if let Some(name) = header {
                response.headers.push(Header {
                    name: name.into(),
                    value: b"x=y".to_vec(),
                });
            }
            let parser = stream(&worker, &response);
            parser.on_body(&response.final_url, 200, &response.headers, body);
            parser.on_response(&response);
            let (doc, early) = parser.finish();
            assert!(doc.is_some());
            assert!(early.requests.is_empty());
        }
    }

    #[test]
    fn changed_source_is_discarded_and_dropping_the_navigation_cancels_unclaimed_work() {
        let worker = worker();
        let response = html(b"<p>replacement", "text/html; charset=utf-8");
        let parser = stream(&worker, &response);
        parser.on_body(&response.final_url, 200, &response.headers, b"<img src=/x>");
        let cancel = lock(&parser.0).discovery.resources.requests[0]
            .handle
            .cancellation_token();
        parser.on_response(&response);
        assert!(parser.source().is_none());
        assert!(parser.finish().0.is_none());
        drop(parser);
        assert!(cancel.is_cancelled());
    }
}
