//! Navigation-local HTML tree construction and speculative resource work.
//! Only the final, validated response can supply a document or execute code.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};

use render_core::document::{
    Document, DocumentRenderOptions, ExternalStyleSheets, streaming_stylesheet_url,
};
use render_core::dom::{Dom, DomRevision, NodeId, NodeKind};
use render_core::html::{DocumentParser, HtmlDecodeOptions, HtmlEncodingSource, decode_html_bytes};
use render_core::image::{
    DecodedImage, ImageFormat, ImageLimits, ImageResourceKey, ImageResources, ImageSource,
    decode_image, sniff_image_format,
};
use render_core::js::{CompiledScript, RuntimeLimits};
use render_core::script::{ScriptSource, streaming_script};
use render_net::{
    ContentType, CookieJar, FetchRequest, FetchResponse, FetchResult, Header, NetworkWorker,
    RequestHandle, TransferObserver, Url,
};

use crate::cache::HttpCache;
use crate::images::{IMAGE_ACCEPT, ImageFetchPlan, plan_images};
use crate::resources::{CSS_ACCEPT, ParsedCss, parse_response, plan_external_style_sheets};
use crate::scripts::SCRIPT_ACCEPT;

const MAX_EARLY: usize = 12;
const MAX_EARLY_IMAGES: usize = 3;
const MAX_PREPARED_BYTES: usize = 8 * 1024 * 1024;
const MAX_PREPARATION_JOBS: usize = 8;
// Process-wide speculative queued + running wire-body ownership, in addition
// to the existing per-navigation prepared-product bounds.
const MAX_PREPARATION_IN_FLIGHT_BYTES: usize = 8 * 1024 * 1024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum Product {
    Css(Box<ParsedCss>),
    Image(ImageFormat, Arc<DecodedImage>),
    Script(CompiledScript, RuntimeLimits),
}

struct Entry {
    url: Url,
    content_type: Option<ContentType>,
    bytes: Vec<u8>,
    preview_eligible: bool,
    product: Product,
}

impl Entry {
    fn matches_preview_response(&self, response: &FetchResponse) -> bool {
        self.preview_eligible
            && self.url == response.requested_url
            && self.url == response.final_url
            && self.content_type == response.content_type
            && self.bytes == response.body
            && response.status.as_u16() == 200
            && response.redirects.is_empty()
            && !response.headers.iter().any(|h| {
                h.name.eq_ignore_ascii_case("set-cookie")
                    || h.name.eq_ignore_ascii_case("content-security-policy")
            })
    }
}

/// Shared only by a single navigation and its apply jobs. Verify exact bytes
/// and decoding metadata before adoption, including after DOM re-planning.
#[derive(Default)]
struct PreparedState {
    entries: Vec<Entry>,
    tickets: HashMap<Url, u64>,
    next_ticket: u64,
    admission_closed: bool,
    #[cfg(test)]
    gate: Option<Arc<TestPreparationGate>>,
}

#[derive(Clone, Default)]
pub struct PreparedResources(Arc<Mutex<PreparedState>>);

impl std::fmt::Debug for PreparedResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedResources").finish_non_exhaustive()
    }
}

impl PreparedResources {
    fn close_admission(&self) {
        lock(&self.0).admission_closed = true;
    }

    fn take(
        &self,
        response: &FetchResponse,
        matches: impl Fn(&Product) -> bool,
    ) -> Option<Product> {
        let mut state = lock(&self.0);
        // The canonical consumer must never wait behind speculative work.
        // If the product is not already ready, revoke that ticket; a queued
        // task skips its CPU work and a running task cannot publish late.
        state.tickets.remove(&response.final_url);
        let index = state.entries.iter().position(|item| {
            item.url == response.final_url
                && item.content_type == response.content_type
                && matches(&item.product)
                && item.bytes == response.body
        })?;
        Some(state.entries.swap_remove(index).product)
    }

    pub(crate) fn take_css(&self, response: &FetchResponse) -> Option<ParsedCss> {
        match self.take(response, |p| matches!(p, Product::Css(_)))? {
            Product::Css(css) => Some(*css),
            _ => None,
        }
    }

    /// Revalidate the actual settled transport response before handing its
    /// exact shared PNG/JPEG to the newly committed document.
    #[must_use]
    pub fn preview_image_exact(&self, response: &FetchResponse) -> Option<Arc<DecodedImage>> {
        let state = lock(&self.0);
        state.entries.iter().find_map(|entry| match &entry.product {
            Product::Image(ImageFormat::Png | ImageFormat::Jpeg, image)
                if entry.matches_preview_response(response) =>
            {
                Some(Arc::clone(image))
            }
            _ => None,
        })
    }

    pub fn discard_preview_image(&self, response: &FetchResponse) {
        lock(&self.0).entries.retain(|entry| {
            !matches!(entry.product, Product::Image(..))
                || !entry.matches_preview_response(response)
        });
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
            Product::Image(_, image) => Some(Arc::unwrap_or_clone(image)),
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
        let state = lock(&self.0);
        let entries = &state.entries;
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
        {
            let state = lock(&self.0);
            if state.admission_closed || state.entries.len() + state.tickets.len() >= 32 {
                return None;
            }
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
        // A network worker owns neither the JS compiler nor image decoder.
        // Admission is nonblocking; saturation simply leaves the exact
        // canonical response to the normal consumer.
        if let Some(pool) = EARLY_PREPARATION.get_or_init(PreparationPool::start) {
            pool.submit(&self.prepared, self.kind, self.limits, response);
        }
    }
}

struct PreparationJob {
    prepared: Weak<Mutex<PreparedState>>,
    ticket: u64,
    kind: ResourceKind,
    limits: RuntimeLimits,
    response: FetchResponse,
}

#[derive(Default)]
struct PreparationQueue {
    jobs: VecDeque<PreparationJob>,
    reserved_jobs: usize,
    reserved_bytes: usize,
}

struct PreparationPool {
    queue: Arc<(Mutex<PreparationQueue>, Condvar)>,
}

static EARLY_PREPARATION: OnceLock<Option<PreparationPool>> = OnceLock::new();

impl PreparationPool {
    fn start() -> Option<Self> {
        let queue = Arc::new((Mutex::new(PreparationQueue::default()), Condvar::new()));
        // Preserve a low CPU/memory footprint on small machines; never tie
        // transport progress to resources that need potentially expensive
        // JS compilation or native pixel decoding.
        let workers = std::thread::available_parallelism().map_or(1, |count| count.get().min(2));
        let mut started = 0;
        for index in 0..workers {
            let worker_queue = Arc::clone(&queue);
            if std::thread::Builder::new()
                .name(format!("navigation-prepare-{index}"))
                .stack_size(64 * 1024 * 1024)
                .spawn(move || preparation_worker(&worker_queue))
                .is_ok()
            {
                started += 1;
            }
        }
        (started != 0).then_some(Self { queue })
    }

    fn submit(
        &self,
        prepared: &PreparedResources,
        kind: ResourceKind,
        limits: RuntimeLimits,
        response: &FetchResponse,
    ) {
        let bytes = response.body.len();
        {
            let mut queue = lock(&self.queue.0);
            if queue.reserved_jobs >= MAX_PREPARATION_JOBS
                || queue.reserved_bytes.saturating_add(bytes) > MAX_PREPARATION_IN_FLIGHT_BYTES
            {
                return;
            }
            queue.reserved_jobs += 1;
            queue.reserved_bytes += bytes;
        }
        let ticket = {
            let mut state = lock(&prepared.0);
            if state.admission_closed
                || state.entries.len() + state.tickets.len() >= 32
                || state.tickets.contains_key(&response.final_url)
                || state
                    .entries
                    .iter()
                    .any(|entry| entry.url == response.final_url)
            {
                drop(state);
                release_preparation(&self.queue, bytes);
                return;
            }
            state.next_ticket = state.next_ticket.saturating_add(1);
            let ticket = state.next_ticket;
            state.tickets.insert(response.final_url.clone(), ticket);
            ticket
        };
        // Reserve globally before cloning the transfer body; the owned bytes
        // move directly into the prepared product, rather than being copied
        // again after CPU preparation.
        let job = PreparationJob {
            prepared: Arc::downgrade(&prepared.0),
            ticket,
            kind,
            limits,
            response: response.clone(),
        };
        lock(&self.queue.0).jobs.push_back(job);
        self.queue.1.notify_one();
    }
}

fn release_preparation(queue: &(Mutex<PreparationQueue>, Condvar), bytes: usize) {
    let mut state = lock(&queue.0);
    state.reserved_jobs -= 1;
    state.reserved_bytes -= bytes;
}

fn preparation_worker(queue: &(Mutex<PreparationQueue>, Condvar)) {
    loop {
        let job = {
            let mut state = lock(&queue.0);
            while state.jobs.is_empty() {
                state = queue
                    .1
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            // Work-conserving priority: CSS unlocks first style/paint, but
            // never idle a worker while independent script/image work exists.
            let index = state
                .jobs
                .iter()
                .position(|job| job.kind == ResourceKind::Css)
                .unwrap_or(0);
            state
                .jobs
                .remove(index)
                .expect("nonempty preparation queue")
        };
        let bytes = job.response.body.len();
        let url = job.response.final_url.clone();
        let ticket = job.ticket;
        let owner = job.prepared.clone();
        let completed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run()));
        if completed.is_err()
            && let Some(owner) = owner.upgrade()
        {
            let mut state = lock(&owner);
            if state.tickets.get(&url) == Some(&ticket) {
                state.tickets.remove(&url);
            }
        }
        release_preparation(queue, bytes);
    }
}

impl PreparationJob {
    fn run(self) {
        let Some(owner) = self.prepared.upgrade() else {
            return;
        };
        let response = &self.response;
        if lock(&owner).tickets.get(&response.final_url) != Some(&self.ticket) {
            return;
        }
        #[cfg(test)]
        {
            let gate = lock(&owner).gate.clone();
            if let Some(gate) = gate
                && gate.kind == self.kind
            {
                let _ = gate.started.send(());
                let _ = lock(&gate.release).recv_timeout(std::time::Duration::from_secs(10));
            }
        }
        if lock(&owner).tickets.get(&response.final_url) != Some(&self.ticket) {
            return;
        }
        let product = prepare_product(self.kind, self.limits, response);
        let preview_eligible = response.requested_url == response.final_url
            && response.redirects.is_empty()
            && response.status.as_u16() == 200
            && !response.headers.iter().any(|h| {
                h.name.eq_ignore_ascii_case("set-cookie")
                    || h.name.eq_ignore_ascii_case("content-security-policy")
            });
        let mut state = lock(&owner);
        if state.tickets.get(&response.final_url) != Some(&self.ticket) {
            return;
        }
        state.tickets.remove(&response.final_url);
        let Some(product) = product else {
            return;
        };
        if Arc::strong_count(&owner) == 1
            || (matches!(product, Product::Image(..))
                && state
                    .entries
                    .iter()
                    .filter(|entry| matches!(entry.product, Product::Image(..)))
                    .count()
                    >= MAX_EARLY_IMAGES)
            || state.entries.len() >= 32
            || state
                .entries
                .iter()
                .map(|entry| entry.bytes.len())
                .sum::<usize>()
                .saturating_add(response.body.len())
                > MAX_PREPARED_BYTES
        {
            return;
        }
        state.entries.push(Entry {
            url: self.response.final_url,
            content_type: self.response.content_type,
            bytes: self.response.body,
            preview_eligible,
            product,
        });
    }
}

#[cfg(test)]
struct TestPreparationGate {
    kind: ResourceKind,
    started: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

fn prepare_product(
    kind: ResourceKind,
    limits: RuntimeLimits,
    response: &FetchResponse,
) -> Option<Product> {
    Some(match kind {
        ResourceKind::Css => {
            if response
                .content_type
                .as_ref()
                .is_some_and(|kind| kind.media_type != "text/css")
            {
                return None;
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
                return None;
            }
            let source = std::str::from_utf8(&response.body).ok()?;
            let script = if module {
                CompiledScript::compile_module(source, &limits)
            } else {
                CompiledScript::compile(source, &limits)
            }
            .ok()?;
            Product::Script(script, limits)
        }
        ResourceKind::Image => {
            let format = sniff_image_format(&response.body)?;
            if format == ImageFormat::Svg {
                return None;
            }
            let limits = ImageLimits {
                max_decoded_bytes: 4 * 1024 * 1024,
                ..ImageLimits::default()
            };
            let image = decode_image(&response.body, format, limits).ok()?;
            Product::Image(format, Arc::new(image))
        }
    })
}

struct Early {
    request: FetchRequest,
    handle: RequestHandle<FetchResult>,
}

/// Unclaimed transfers are cancelled when the navigation is abandoned.
#[derive(Default)]
pub struct EarlyResources {
    requests: Vec<Early>,
    completed: Vec<(FetchRequest, FetchResult)>,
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

    // A preview may show a prepared image only after the actual request's
    // response has settled and matches the product byte-for-byte. Keep that
    // result available for the authoritative document instead of fetching it
    // again or briefly dropping the image at the EOF handoff.
    fn confirm_preview_response(&mut self, entry: &Entry) -> Option<bool> {
        let matches_request = |request: &FetchRequest| {
            request.url == entry.url && request.accept.as_deref() == Some(IMAGE_ACCEPT)
        };
        if let Some((_, result)) = self
            .completed
            .iter()
            .find(|(request, _)| matches_request(request))
        {
            return Some(
                result
                    .as_ref()
                    .is_ok_and(|response| entry.matches_preview_response(response)),
            );
        }
        let Some(index) = self
            .requests
            .iter()
            .position(|resource| matches_request(&resource.request))
        else {
            return Some(false);
        };
        let result = match self.requests[index].handle.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return Some(false),
        };
        let request = self.requests.swap_remove(index).request;
        let matches = result
            .as_ref()
            .is_ok_and(|response| entry.matches_preview_response(response));
        self.completed.push((request, result));
        Some(matches)
    }

    #[must_use]
    pub fn completed_response(&self, request: &FetchRequest) -> Option<&FetchResponse> {
        self.completed
            .iter()
            .find(|(key, _)| key == request)?
            .1
            .as_ref()
            .ok()
    }

    pub fn claim_completed(&mut self, request: &FetchRequest) -> Option<FetchResult> {
        let index = self.completed.iter().position(|(key, _)| key == request)?;
        Some(self.completed.swap_remove(index).1)
    }

    pub fn discard(&mut self, accept: &str) {
        self.completed
            .retain(|(request, _)| request.accept.as_deref() != Some(accept));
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
    preview_count: u8,
    preview_last: Option<(DomRevision, Vec<ImageResourceKey>)>,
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
            preview_count: 0,
            preview_last: None,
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
        if state.preview_count >= 3
            || !state.preview_eligible
            || state.stopped
            || state.discovery.blocked
            || state.document.is_some()
            || state.decoded_bytes > 128 * 1024
        {
            return None;
        }
        let prepared = state.discovery.resources.prepared.clone();
        let entry_count = prepared.0.try_lock().ok()?.entries.len();
        let stamp = (state.decoded_bytes, entry_count);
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
        let image_limits = ImageLimits {
            max_total_decoded_bytes: 8 * 1024 * 1024,
            max_resources: MAX_EARLY_IMAGES,
            ..ImageLimits::default()
        };
        let image_plan = plan_images(&document, &url, image_limits);
        let Ok(preparation) = prepared.0.try_lock() else {
            state.preview_attempt = None;
            return None;
        };
        let entries = &preparation.entries;
        let mut sheets = ExternalStyleSheets::default();
        for resource in plan.resources {
            let entry = entries.iter().find(|entry| {
                entry.preview_eligible
                    && entry
                        .content_type
                        .as_ref()
                        .is_some_and(|c| c.media_type == "text/css")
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
        let (images, image_keys, waiting) = preview_images(
            image_plan,
            entries,
            &url,
            image_limits,
            &mut state.discovery.resources,
        );
        if waiting {
            state.preview_attempt = None;
        }
        let signature = (document.dom().revision(), image_keys.clone());
        if state.preview_last.as_ref() == Some(&signature) {
            return None;
        }
        state.preview_last = Some(signature);
        state.preview_count += 1;
        Some(NavigationPreview {
            document,
            url,
            sheets,
            images,
            image_keys,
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
    pub images: ImageResources,
    pub image_keys: Vec<ImageResourceKey>,
}

fn preview_images(
    image_plan: ImageFetchPlan,
    entries: &[Entry],
    url: &Url,
    image_limits: ImageLimits,
    early: &mut EarlyResources,
) -> (ImageResources, Vec<ImageResourceKey>, bool) {
    let mut images = ImageResources::default();
    let mut image_keys = Vec::new();
    let mut waiting = false;
    for resource in image_plan.resources {
        if resource.key.source != ImageSource::Element
            || resource.key.requested_url.origin() != url.origin()
        {
            continue;
        }
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.preview_eligible && entry.url == resource.key.requested_url)
        else {
            continue;
        };
        let Product::Image(format, image) = &entry.product else {
            continue;
        };
        if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg)
            || !entry.content_type.as_ref().is_some_and(|t| {
                t.media_type
                    == if *format == ImageFormat::Png {
                        "image/png"
                    } else {
                        "image/jpeg"
                    }
            })
        {
            continue;
        }
        match early.confirm_preview_response(entry) {
            Some(true) => {}
            Some(false) => continue,
            None => {
                waiting = true;
                continue;
            }
        }
        if images
            .insert_shared(resource.key.clone(), Arc::clone(image), image_limits)
            .is_ok()
        {
            image_keys.push(resource.key);
        }
    }
    (images, image_keys, waiting)
}

fn static_visible_prefix(dom: &Dom) -> bool {
    let mut pending = vec![(dom.document(), false)];
    let mut visible = false;
    while let Some((node, mut in_body)) = pending.pop() {
        match dom.node(node).map(render_core::dom::Node::kind) {
            Some(NodeKind::Element(element)) => {
                match element.local_name.as_str() {
                    "script"
                        if dom.attribute(node, "src").ok().flatten().is_some()
                            && dom.attribute(node, "defer").ok().flatten().is_some()
                            && dom.attribute(node, "async").ok().flatten().is_none()
                            && dom.attribute(node, "type").ok().flatten().is_none() => {}
                    "meta" if dom.attribute(node, "http-equiv").ok().flatten().is_none() => {}
                    "img"
                        if dom.attribute(node, "srcset").ok().flatten().is_none()
                            && dom.attribute(node, "loading").ok().flatten() != Some("lazy") => {}
                    "img" | "picture" | "script" | "base" | "meta" | "iframe" | "object"
                    | "embed" | "video" | "audio" | "canvas" | "template" | "noscript" => {
                        return false;
                    }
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
        // New speculative work cannot beat the canonical pipeline after EOF.
        state.discovery.resources.prepared.close_admission();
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

    fn serve_preparation_test(
        server: std::net::TcpListener,
        script: Vec<u8>,
    ) -> std::thread::JoinHandle<Vec<String>> {
        use std::io::{BufRead, Write};
        std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = server.accept().unwrap();
                let mut reader = std::io::BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let png: &[u8] = &[
                    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0,
                    0, 1, 8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156,
                    99, 248, 207, 192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73,
                    69, 78, 68, 174, 66, 96, 130,
                ];
                let (mime, body): (_, &[u8]) = match path.as_str() {
                    "/code" => ("text/javascript", &script),
                    "/style" => ("text/css", b"body{color:green}"),
                    "/image" => ("image/png", png),
                    _ => panic!("unexpected {path}"),
                };
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
                socket.write_all(body).unwrap();
                requests.push(path);
            }
            requests
        })
    }

    #[test]
    fn preparation_cpu_work_does_not_occupy_the_single_http_worker() {
        use std::time::{Duration, Instant};
        let network = NetworkWorker::start_with_config(
            HttpTransport::new(FetchConfig::default()),
            NetworkWorkerConfig {
                worker_count: 1,
                ..NetworkWorkerConfig::default()
            },
        )
        .unwrap();
        let script = ("let count=0;
"
        .to_owned()
            + &"count+=1;
"
            .repeat(20_000))
            .into_bytes();
        let script_bytes = script.len();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = Url::parse(&format!("http://{}/", server.local_addr().unwrap())).unwrap();
        let peer = serve_preparation_test(server, script);
        let prepared = PreparedResources::default();
        let limits = RuntimeLimits::default();
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        lock(&prepared.0).gate = Some(Arc::new(TestPreparationGate {
            kind: ResourceKind::Script { module: false },
            started,
            release: Mutex::new(wait_release),
        }));
        let began = Instant::now();
        let code = network.submit_observed(
            FetchRequest::get(base.join("code").unwrap()),
            prepared.observer(ResourceKind::Script { module: false }, limits),
        );
        wait_started.recv_timeout(Duration::from_secs(10)).unwrap();
        // The CPU preparation is deliberately held. Even with exactly one
        // transport worker, this response and two independent transfers must
        // all complete without waiting for the script preparation gate.
        let code = code.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        let css = network.submit_observed(
            FetchRequest::get(base.join("style").unwrap()),
            prepared.observer(ResourceKind::Css, limits),
        );
        let image = network.submit_observed(
            FetchRequest::get(base.join("image").unwrap()),
            prepared.observer(ResourceKind::Image, limits),
        );
        let css = css.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        let image = image.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        let transferred = began.elapsed();
        let deadline = Instant::now() + Duration::from_secs(5);
        // The executor has two workers when the host has two logical CPUs:
        // useful CSS/image CPU products can be ready while the script is held.
        if std::thread::available_parallelism().is_ok_and(|count| count.get() >= 2) {
            while prepared.ready_counts() != (1, 0, 1) {
                assert!(
                    Instant::now() < deadline,
                    "products {:?}",
                    prepared.ready_counts()
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(prepared.ready_counts().1, 0);
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while prepared.ready_counts() != (1, 1, 1) {
            assert!(
                Instant::now() < deadline,
                "products {:?}",
                prepared.ready_counts()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(prepared.take_css(&css).is_some());
        assert!(
            prepared
                .take_image(&image, ImageFormat::Png, ImageLimits::default())
                .is_some()
        );
        assert!(prepared.take_script(&code, false, &limits).is_some());
        assert_eq!(prepared.ready_counts(), (0, 0, 0));
        assert_eq!(peer.join().unwrap(), ["/code", "/style", "/image"]);
        eprintln!(
            "PREPARATION_TRANSPORT_OVERLAP transport_workers=1 script_bytes={script_bytes} all_transfers_before_cpu_release_ms={} exact_products=3 duplicate_requests=0",
            transferred.as_millis()
        );
    }

    #[test]
    fn saturated_preparation_executor_never_reserves_unbounded_bytes_or_tickets() {
        let prepared = PreparedResources::default();
        let response = html(b"body{color:green}", "text/css");
        // A controlled saturated queue (no executor thread is needed here).
        let pool = PreparationPool {
            queue: Arc::new((
                Mutex::new(PreparationQueue {
                    reserved_jobs: MAX_PREPARATION_JOBS,
                    reserved_bytes: MAX_PREPARATION_IN_FLIGHT_BYTES,
                    ..PreparationQueue::default()
                }),
                Condvar::new(),
            )),
        };
        pool.submit(
            &prepared,
            ResourceKind::Css,
            RuntimeLimits::default(),
            &response,
        );
        assert!(lock(&prepared.0).tickets.is_empty());
        let queue = lock(&pool.queue.0);
        assert_eq!(queue.reserved_jobs, MAX_PREPARATION_JOBS);
        assert_eq!(queue.reserved_bytes, MAX_PREPARATION_IN_FLIGHT_BYTES);
        assert!(queue.jobs.is_empty());
    }

    #[test]
    fn canonical_claim_revokes_a_speculative_preparation_ticket() {
        use std::time::Duration;
        let prepared = PreparedResources::default();
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        lock(&prepared.0).gate = Some(Arc::new(TestPreparationGate {
            kind: ResourceKind::Css,
            started,
            release: Mutex::new(wait_release),
        }));
        let response = html(b"body{background:red}", "text/css");
        let observer = prepared
            .observer(ResourceKind::Css, RuntimeLimits::default())
            .unwrap();
        observer.on_response(&response);
        wait_started.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            prepared.take_css(&response).is_none(),
            "canonical path does not block on speculative task"
        );
        assert!(lock(&prepared.0).tickets.is_empty());
        prepared.close_admission();
        release.send(()).unwrap();
        // A new same-URL observer after EOF cannot reopen admission.
        assert!(
            prepared
                .observer(ResourceKind::Css, RuntimeLimits::default())
                .is_none()
        );
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(prepared.ready_counts(), (0, 0, 0));
    }

    #[test]
    fn streamed_preview_admission_fences_parser_blocking_scripts_and_unsafe_metadata() {
        for (head, expected) in [
            (
                "<meta charset=utf-8><script defer src=/code></script>",
                true,
            ),
            ("<script src=/code></script>", false),
            ("<script defer async src=/code></script>", false),
            ("<script defer>document.write('x')</script>", false),
            (
                "<meta http-equiv=refresh content='0;url=/elsewhere'>",
                false,
            ),
            (
                "<meta http-equiv=Content-Security-Policy content=none>",
                false,
            ),
        ] {
            let html = format!("<!doctype html>{head}<body><p>Text</p>");
            let parsed = render_core::html::parse_document(&html);
            assert_eq!(static_visible_prefix(&parsed.dom), expected, "{head}");
        }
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
