//! Navigation-local HTML tree construction and speculative resource work.
//! Only the final, validated response can supply a document or execute code.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};

use render_core::document::{
    Document, DocumentRenderOptions, ExternalStyleSheets, streaming_stylesheet_url,
};
use render_core::dom::{Dom, DomRevision, NodeId, NodeKind};
use render_core::html::{
    DocumentParser, HtmlDecodeOptions, HtmlEncodingSource, decode_html_bytes,
    decode_html_document_bytes,
};
use render_core::image::{
    DecodedImage, ImageFormat, ImageLimits, ImageResourceKey, ImageResources, ImageSource,
    decode_image, sniff_image_format,
};
use render_core::js::{CompiledScript, RuntimeLimits};
use render_core::script::{ScriptSource, streaming_script};
use render_net::{
    CompletionWake, ContentType, CookieJar, FetchRequest, FetchResponse, FetchResult, Header,
    NetworkWorker, RequestHandle, TransferObserver, Url,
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
    wake: CompletionWake,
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
    fn with_wake(wake: CompletionWake) -> Self {
        Self(Arc::new(Mutex::new(PreparedState {
            wake,
            ..PreparedState::default()
        })))
    }

    fn close_admission(&self) {
        lock(&self.0).admission_closed = true;
    }

    fn cancel(&self) {
        let mut state = lock(&self.0);
        state.admission_closed = true;
        state.tickets.clear();
        state.entries.clear();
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
    ) -> Option<Arc<DecodedImage>> {
        if limits != ImageLimits::default() {
            return None;
        }
        match self.take(
            response,
            |p| matches!(p, Product::Image(f, _) if *f == format),
        )? {
            Product::Image(_, image) => Some(image),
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
        let wake = state.wake.clone();
        drop(state);
        // The entry is visible before the event loop can drain it. Do not
        // post while holding a lock the consumer may need.
        wake.notify();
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

/// Admission state for speculative resource discovery while the decoding
/// decision is tentative. The closed state retains the proven byte count for
/// a possible canonical restart, but cannot admit further resources.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TentativeAsciiPrefix {
    NotTentative,
    Open(usize),
    Closed(usize),
}

impl TentativeAsciiPrefix {
    fn len(self) -> Option<usize> {
        match self {
            Self::NotTentative => None,
            Self::Open(len) | Self::Closed(len) => Some(len),
        }
    }
}

struct State {
    discovery: Discovery,
    cancelled: Arc<AtomicBool>,
    response_received: bool,
    parser: DocumentParser,
    consumed: usize,
    decoder: Option<encoding_rs::Decoder>,
    decoded_bytes: usize,
    // Only a tentative fallback may be re-decoded. Before its first
    // non-ASCII/stateful byte, parser-created resource URLs are invariant
    // across HTML-compatible encodings and can be fetched speculatively.
    tentative_ascii_prefix: TentativeAsciiPrefix,
    stopped: bool,
    document: Option<Document>,
    source: Option<Arc<str>>,
    preview_eligible: bool,
    preview_attempt: Option<(usize, usize)>,
    preview_count: u8,
    preview_last: Option<(DomRevision, Vec<ImageResourceKey>)>,
}

const MAX_STREAM_PARSER_PREFIX: usize = 256 * 1024;
const STREAM_PARSER_SLICE: usize = 16 * 1024;
const MAX_STREAM_PARSER_JOBS: usize = 8;
const MAX_FINAL_PARSE_BYTES: usize = 64 * 1024 * 1024;

/// Each scheduled navigation has at most one queue entry and one decoder.
/// Pending + actively parsed suffix bytes never exceed the prefix bound.
struct ParseMailbox {
    base: Url,
    headers: Option<Vec<Header>>,
    pending: Vec<u8>,
    start: usize,
    end: usize,
    scheduled: bool,
    closed: bool,
}

enum ParserJob {
    Prefix(Weak<NavigationStream>),
    Final {
        stream: Weak<NavigationStream>,
        response: Box<FetchResponse>,
        ready: std::sync::mpsc::Sender<FetchResponse>,
    },
}

#[derive(Default)]
struct ParserQueue {
    jobs: VecDeque<ParserJob>,
    reserved: usize,
    final_bytes: usize,
    // Only wake for a released parser slot when a final response actually
    // encountered backpressure; ordinary tiny prefix arrivals need no edge
    // unless a token-complete paintable body has changed.
    waiting_wake: Option<CompletionWake>,
}

struct ParserPool {
    queue: Arc<(Mutex<ParserQueue>, Condvar)>,
}

static PARSER_POOL: OnceLock<Option<ParserPool>> = OnceLock::new();

impl ParserPool {
    fn global() -> Option<&'static Self> {
        PARSER_POOL.get_or_init(Self::start).as_ref()
    }

    fn start() -> Option<Self> {
        let queue = Arc::new((Mutex::new(ParserQueue::default()), Condvar::new()));
        let count = std::thread::available_parallelism().map_or(1, |n| n.get().min(2));
        let mut started = 0;
        for index in 0..count {
            let queue = Arc::clone(&queue);
            if std::thread::Builder::new()
                .name(format!("render-html-parser-{index}"))
                // Match the existing transport parser stack for deeply
                // nested real-world HTML. Reservation is virtual; there are
                // at most two parser workers.
                .stack_size(64 * 1024 * 1024)
                .spawn(move || parser_worker(&queue))
                .is_ok()
            {
                started += 1;
            }
        }
        (started != 0).then_some(Self { queue })
    }

    fn schedule(&self, stream: Weak<NavigationStream>) -> bool {
        let mut queue = lock(&self.queue.0);
        if queue.reserved >= MAX_STREAM_PARSER_JOBS {
            return false;
        }
        queue.reserved += 1;
        queue.jobs.push_back(ParserJob::Prefix(stream));
        self.queue.1.notify_one();
        true
    }

    fn cancel_queued(&self, owner: &Weak<NavigationStream>) {
        let mut queue = lock(&self.queue.0);
        let mut jobs = 0;
        let mut bytes = 0;
        queue.jobs.retain(|job| {
            let (stream, size) = match job {
                ParserJob::Prefix(stream) => (stream, 0),
                ParserJob::Final {
                    stream, response, ..
                } => (stream, response.body.len()),
            };
            if Weak::ptr_eq(stream, owner) {
                jobs += 1;
                bytes += size;
                false
            } else {
                true
            }
        });
        queue.reserved -= jobs;
        queue.final_bytes -= bytes;
        let waiting = if jobs == 0 {
            None
        } else {
            queue.waiting_wake.take()
        };
        drop(queue);
        if let Some(wake) = waiting {
            wake.notify();
        }
    }

    fn schedule_final(
        &self,
        stream: Weak<NavigationStream>,
        response: FetchResponse,
    ) -> Result<std::sync::mpsc::Receiver<FetchResponse>, Box<FetchResponse>> {
        let mut queue = lock(&self.queue.0);
        let bytes = response.body.len();
        if queue.reserved >= MAX_STREAM_PARSER_JOBS
            || queue.final_bytes.saturating_add(bytes) > MAX_FINAL_PARSE_BYTES
        {
            if let Some(stream) = stream.upgrade() {
                queue.waiting_wake = Some(stream.wake.clone());
            }
            return Err(Box::new(response));
        }
        let (ready, receiver) = std::sync::mpsc::channel();
        queue.reserved += 1;
        queue.final_bytes += bytes;
        let index = queue
            .jobs
            .iter()
            .position(|job| matches!(job, ParserJob::Prefix(_)))
            .unwrap_or(queue.jobs.len());
        queue.jobs.insert(
            index,
            ParserJob::Final {
                stream,
                response: Box::new(response),
                ready,
            },
        );
        self.queue.1.notify_one();
        Ok(receiver)
    }
}

fn parser_worker(queue: &(Mutex<ParserQueue>, Condvar)) {
    loop {
        let job = {
            let mut queue_guard = lock(&queue.0);
            while queue_guard.jobs.is_empty() {
                queue_guard = queue
                    .1
                    .wait(queue_guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            queue_guard.jobs.pop_front().expect("parser job available")
        };
        let mut wake = None;
        let final_bytes = match job {
            ParserJob::Prefix(stream) => {
                if let Some(stream) = stream.upgrade() {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        stream.drain_parser();
                    }));
                    if outcome.is_err() {
                        stream.stop_speculation();
                    }
                }
                0
            }
            ParserJob::Final {
                stream,
                response,
                ready,
            } => {
                let bytes = response.body.len();
                if let Some(stream) = stream.upgrade() {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        stream.finalize_response(&response);
                    }));
                    if outcome.is_err() {
                        stream.stop_speculation();
                        lock(&stream.state).cancel_early();
                    }
                    // Always return original response ownership, even on a
                    // parser failure; the authoritative fallback is intact.
                    let _ = ready.send(*response);
                    wake = Some(stream.wake.clone());
                }
                bytes
            }
        };
        let mut queue = lock(&queue.0);
        queue.reserved -= 1;
        queue.final_bytes -= final_bytes;
        let waiting = queue.waiting_wake.take();
        drop(queue);
        // Final result and capacity are now both observable. A parked final
        // response can retry without waiting for the timer; without an actual
        // waiter, a non-paintable prefix must not cause periodic UI activity.
        if let Some(wake) = wake {
            wake.notify();
        }
        if let Some(wake) = waiting {
            wake.notify();
        }
    }
}

/// Owns a private partial DOM. Never publishes partial data to the live page.
pub struct NavigationStream {
    state: Mutex<State>,
    mailbox: Mutex<ParseMailbox>,
    owner: Weak<Self>,
    wake: CompletionWake,
    cancelled: Arc<AtomicBool>,
    eof_seen: AtomicBool,
    #[cfg(test)]
    final_parser_gate: Mutex<Option<TestParserGate>>,
    #[cfg(test)]
    parser_gate: Mutex<Option<TestParserGate>>,
}

#[cfg(test)]
struct TestParserGate {
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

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
        let wake = network.completion_wake();
        Arc::new_cyclic(|owner| {
            let cancelled = Arc::new(AtomicBool::new(false));
            Self {
                state: Mutex::new(State {
                    discovery: Discovery {
                        network,
                        cookies,
                        base: base.clone(),
                        limits,
                        known: cache.map(HttpCache::known_resources).unwrap_or_default(),
                        resources: EarlyResources {
                            requests: Vec::new(),
                            completed: Vec::new(),
                            prepared: PreparedResources::with_wake(wake.clone()),
                        },
                        images: 0,
                        blocked: false,
                    },
                    cancelled: Arc::clone(&cancelled),
                    response_received: false,
                    parser: DocumentParser::new(true),
                    consumed: 0,
                    decoder: None,
                    decoded_bytes: 0,
                    tentative_ascii_prefix: TentativeAsciiPrefix::NotTentative,
                    stopped: false,
                    document: None,
                    source: None,
                    preview_eligible: false,
                    preview_attempt: None,
                    preview_count: 0,
                    preview_last: None,
                }),
                mailbox: Mutex::new(ParseMailbox {
                    base,
                    headers: None,
                    pending: Vec::new(),
                    start: 0,
                    end: 0,
                    scheduled: false,
                    closed: false,
                }),
                owner: owner.clone(),
                wake,
                cancelled,
                eof_seen: AtomicBool::new(false),
                #[cfg(test)]
                final_parser_gate: Mutex::new(None),
                #[cfg(test)]
                parser_gate: Mutex::new(None),
            }
        })
    }

    fn close_parser_mailbox(&self) {
        let mut mailbox = lock(&self.mailbox);
        mailbox.closed = true;
        mailbox.pending = Vec::new();
        mailbox.headers = None;
    }

    /// Superseded navigations stop discovery without waiting for the parser.
    /// An already executing bounded chunk checks cancellation before emitting
    /// resources; dropping its early handles cancels unclaimed network work.
    pub fn cancel_speculation(&self) {
        self.stop_speculation();
        lock(&self.mailbox).scheduled = false;
        if let Some(pool) = PARSER_POOL.get().and_then(Option::as_ref) {
            pool.cancel_queued(&self.owner);
        }
    }

    fn stop_speculation(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.close_parser_mailbox();
        if let Ok(mut state) = self.state.try_lock() {
            state.cancel_early();
        }
    }

    fn drain_parser(&self) {
        loop {
            let (base, headers, start, bytes) = {
                let mut mailbox = lock(&self.mailbox);
                if mailbox.closed || mailbox.pending.is_empty() {
                    mailbox.scheduled = false;
                    return;
                }
                let start = mailbox.start;
                let bytes = if mailbox.pending.len() > STREAM_PARSER_SLICE {
                    let remaining = mailbox.pending.split_off(STREAM_PARSER_SLICE);
                    std::mem::replace(&mut mailbox.pending, remaining)
                } else {
                    std::mem::take(&mut mailbox.pending)
                };
                mailbox.start += bytes.len();
                (
                    mailbox.base.clone(),
                    mailbox.headers.clone().unwrap_or_default(),
                    start,
                    bytes,
                )
            };
            #[cfg(test)]
            if let Some(gate) = lock(&self.parser_gate).take() {
                let _ = gate.started.send(());
                let _ = gate
                    .release
                    .recv_timeout(std::time::Duration::from_secs(10));
            }
            let (consumed, stopped, preview_progress) = {
                let mut state = lock(&self.state);
                let previous_decoded = state.decoded_bytes;
                if self.cancelled.load(Ordering::Acquire) {
                    state.cancel_early();
                } else if !state.response_received {
                    state.consume_prefix(&base, &headers, start, &bytes);
                }
                if self.cancelled.load(Ordering::Acquire) {
                    state.cancel_early();
                }
                (
                    state.consumed,
                    state.stopped || state.response_received,
                    state.preview_eligible
                        && state.preview_count < 3
                        && !state.discovery.blocked
                        && state.decoded_bytes <= 128 * 1024
                        && state.decoded_bytes > previous_decoded
                        && state.parser.has_complete_body_prefix(1024),
                )
            };
            if preview_progress && !stopped {
                // A complete eligible prefix may now have ready CSS and
                // images. Never wait for the remainder of the network body
                // or the host's frame timer to let it request a paint.
                self.wake.notify();
            }
            let mut mailbox = lock(&self.mailbox);
            if mailbox.closed || stopped {
                mailbox.closed = true;
                mailbox.pending = Vec::new();
                mailbox.headers = None;
                mailbox.scheduled = false;
                return;
            }
            // Sniffing may need more bytes before a decoder exists. Do not
            // spin on an unchanged prefix; a later observer callback already
            // carries the cumulative bytes and can fill this gap again.
            let parsed_end = start + bytes.len();
            if consumed < parsed_end {
                if consumed < start || mailbox.pending.is_empty() {
                    mailbox.pending.clear();
                    mailbox.start = consumed;
                    mailbox.end = consumed;
                    mailbox.scheduled = false;
                    return;
                }
                let mut unconsumed = bytes[consumed.saturating_sub(start)..].to_vec();
                unconsumed.append(&mut mailbox.pending);
                mailbox.pending = unconsumed;
                mailbox.start = consumed;
            }
            if mailbox.pending.is_empty() {
                mailbox.scheduled = false;
                return;
            }
        }
    }

    /// Is there a worker to take ownership of the final body? In the rare
    /// event thread creation failed, the browser can use its canonical path.
    #[must_use]
    pub fn final_parser_available() -> bool {
        ParserPool::global().is_some()
    }

    /// Move the already downloaded body into bounded parser work. Admission
    /// failure returns the exact same allocation so the event loop can park
    /// and retry it without a body clone or waiting for any parser thread.
    ///
    /// # Errors
    /// Returns the original owned response when the queue or byte cap is full.
    pub fn submit_final_response(
        &self,
        response: FetchResponse,
    ) -> Result<std::sync::mpsc::Receiver<FetchResponse>, Box<FetchResponse>> {
        self.eof_seen.store(true, Ordering::Release);
        self.close_parser_mailbox();
        let Some(pool) = ParserPool::global() else {
            return Err(Box::new(response));
        };
        pool.schedule_final(self.owner.clone(), response)
    }

    #[must_use]
    pub fn prepared(&self) -> PreparedResources {
        lock(&self.state).discovery.resources.prepared.clone()
    }

    #[must_use]
    pub fn source(&self) -> Option<Arc<str>> {
        lock(&self.state).source.clone()
    }

    /// A deliberately inert image of a safe, small streamed prefix. No
    /// scripts, network effects or live DOM/CSSOM are exposed. A failed or
    /// superseded navigation discards it without committing the prefix.
    #[must_use]
    pub fn take_preview(&self) -> Option<NavigationPreview> {
        if self.eof_seen.load(Ordering::Acquire) {
            return None;
        }
        let mut state = self.state.try_lock().ok()?;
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
        let mut state = lock(&self.state);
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

/// Both HTTP/1's decoded reader and HTTP/2's decoded prefix support these
/// exact single wire codings. Do not treat an unsupported, stacked or repeated
/// declaration as decoded bytes, even when the prefix looks like HTML.
fn preview_decoded_content_encoding(headers: &[Header]) -> bool {
    let mut encodings = headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("content-encoding"));
    encodings
        .next()
        .is_none_or(|h| matches!(h.value.as_slice(), b"gzip" | b"br" | b"identity"))
        && encodings.next().is_none()
}

impl State {
    fn cancel_early(&mut self) {
        self.stopped = true;
        self.document = None;
        self.source = None;
        self.preview_eligible = false;
        self.discovery.resources.prepared.cancel();
        self.discovery.resources = EarlyResources::default();
    }

    fn consume_prefix(&mut self, url: &Url, headers: &[Header], start: usize, bytes: &[u8]) {
        if self.stopped
            || self.response_received
            || start > self.consumed
            || start + bytes.len() <= self.consumed
        {
            return;
        }
        if self.decoder.is_none() {
            if start != 0 {
                return;
            }
            self.begin(url, headers, bytes, false);
        }
        if self.decoder.is_some() && !self.stopped {
            self.feed(&bytes[self.consumed - start..], false);
        }
    }

    fn feed(&mut self, bytes: &[u8], last: bool) {
        let prefix = match self.tentative_ascii_prefix {
            TentativeAsciiPrefix::NotTentative => {
                self.feed_decoded(bytes, last, true);
                return;
            }
            TentativeAsciiPrefix::Closed(_) => {
                self.feed_decoded(bytes, last, false);
                return;
            }
            TentativeAsciiPrefix::Open(prefix) => prefix,
        };
        // Printable ASCII plus TAB/CR/LF is encoding-invariant in the
        // initial state of supported HTML encodings. In particular, do not
        // consider ESC or any other stateful/control byte safe. Complete
        // tokens crossing the boundary can only be discovered in the
        // deferred half, so no uncertain URL can be submitted.
        let safe = bytes
            .iter()
            .position(|byte| !matches!(*byte, b'\t' | b'\r' | b'\n' | 0x20..=0x7e))
            .unwrap_or(bytes.len());
        let prefix = prefix + safe;
        if safe == bytes.len() {
            self.tentative_ascii_prefix = TentativeAsciiPrefix::Open(prefix);
            self.feed_decoded(bytes, last, true);
        } else {
            if safe != 0 {
                self.feed_decoded(&bytes[..safe], false, true);
            }
            self.tentative_ascii_prefix = TentativeAsciiPrefix::Closed(prefix);
            if !self.stopped {
                self.feed_decoded(&bytes[safe..], last, false);
            }
        }
    }

    fn feed_decoded(&mut self, bytes: &[u8], last: bool, discover: bool) {
        let Some(decoder) = &mut self.decoder else {
            return;
        };
        let mut offset = 0;
        let mut buffer = [0; 16 * 1024];
        loop {
            if self.cancelled.load(Ordering::Acquire) {
                self.stopped = true;
                return;
            }
            let (result, read, written, _) =
                decoder.decode_to_utf8(&bytes[offset..], &mut buffer, last);
            offset += read;
            self.decoded_bytes += written;
            if self.decoded_bytes > 32 * 1024 * 1024 {
                self.stopped = true;
                return;
            }
            let text = std::str::from_utf8(&buffer[..written]).expect("decoder emits UTF-8");
            self.parser.push(text, |dom, node| {
                if discover && !self.cancelled.load(Ordering::Acquire) {
                    self.discovery.discover(dom, node);
                }
            });
            if result == encoding_rs::CoderResult::InputEmpty {
                break;
            }
        }
        self.consumed += offset;
    }

    fn verified_tentative_prefix(&self, response: &[u8], canonical: &str) -> bool {
        self.tentative_ascii_prefix
            .len()
            .and_then(|len| response.get(..len))
            .and_then(|prefix| std::str::from_utf8(prefix).ok())
            .is_some_and(|prefix| {
                canonical.starts_with(prefix) && self.parser.matches_source_prefix(prefix)
            })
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
            && preview_decoded_content_encoding(headers);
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
        // No valid charset yet: retain only encoding-invariant ASCII
        // prefix work until the authoritative decode. Ordinary ASCII head
        // CSS/scripts still overlap transfer. BOM/transport/early-meta
        // streaming is unchanged.
        self.tentative_ascii_prefix = if decision.source == HtmlEncodingSource::Fallback {
            TentativeAsciiPrefix::Open(0)
        } else {
            TentativeAsciiPrefix::NotTentative
        };
        // A BOM can override the explicit charset. The provisional parser
        // must use the same UTF-8 encoding its admission proof assumes.
        self.preview_eligible &= decision.encoding == encoding_rs::UTF_8;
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
        if status != 200 || self.cancelled.load(Ordering::Acquire) {
            return;
        }
        let Some(pool) = ParserPool::global() else {
            return;
        };
        let mut mailbox = lock(&self.mailbox);
        let end = body.len().min(MAX_STREAM_PARSER_PREFIX);
        if mailbox.closed || *url != mailbox.base || end <= mailbox.end {
            return;
        }
        if mailbox.headers.is_none() {
            if ContentType::from_headers(headers)
                .is_none_or(|content| content.media_type != "text/html")
            {
                mailbox.closed = true;
                return;
            }
            mailbox.headers = Some(headers.to_vec());
        }
        if !mailbox.scheduled {
            if !pool.schedule(self.owner.clone()) {
                return;
            }
            mailbox.scheduled = true;
        }
        // Transport gives cumulative decoded bytes; append only the unseen
        // suffix and return without waiting for HTML token/tree work.
        let start = mailbox.end;
        mailbox.pending.extend_from_slice(&body[start..end]);
        mailbox.end = end;
    }

    fn on_response(&self, _response: &FetchResponse) {
        self.eof_seen.store(true, Ordering::Release);
        self.close_parser_mailbox();
    }
}

impl NavigationStream {
    /// Finish authoritative decoding and parsing after transport has returned.
    /// The desktop owns this work via its bounded parser executor; a
    /// synchronous headless caller may complete it on its own thread.
    pub(crate) fn finalize_response(&self, response: &FetchResponse) {
        #[cfg(test)]
        if let Some(gate) = lock(&self.final_parser_gate).take() {
            let _ = gate.started.send(());
            let _ = gate
                .release
                .recv_timeout(std::time::Duration::from_secs(10));
        }
        let mut state = lock(&self.state);
        state.response_received = true;
        if self.cancelled.load(Ordering::Acquire) {
            state.cancel_early();
            return;
        }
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
            state.cancel_early();
            return;
        }
        if state.decoder.is_none() {
            state.begin(&response.final_url, &response.headers, &response.body, true);
        }
        let Some(tail) = response.body.get(state.consumed..) else {
            state.cancel_early();
            return;
        };
        if state.decoder.is_none() || state.stopped {
            state.cancel_early();
            return;
        }
        state.feed(tail, true);
        if state.stopped {
            state.cancel_early();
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
        let Ok(decoded) = decode_html_document_bytes(&response.body, &options) else {
            state.cancel_early();
            return;
        };
        if self.cancelled.load(Ordering::Acquire) {
            state.cancel_early();
            return;
        }
        if state.parser.matches_source(&decoded.text) {
            let parser = std::mem::replace(&mut state.parser, DocumentParser::new(true));
            let output = parser.finish(|dom, node| {
                if !self.cancelled.load(Ordering::Acquire) {
                    state.discovery.discover(dom, node);
                }
            });
            if self.cancelled.load(Ordering::Acquire) {
                state.cancel_early();
            } else {
                state.document = Some(Document::from_parsed(output));
                state.source = Some(decoded.text.into());
            }
        } else if decoded.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == render_core::html::HtmlDecodeDiagnosticCode::LateMetaEncodingChange
        }) && state.verified_tentative_prefix(&response.body, &decoded.text)
        {
            // Discard the tentative DOM and reparse the authoritative text.
            // Only complete resource tokens in the verified ASCII prefix
            // were ever admitted. Their exact FetchRequest handles and
            // byte-validated prepared products can be claimed once by the
            // canonical DOM's normal loading plan; unclaimed work is dropped.
            // No script ran and no preview was published for this tentative
            // encoding. Later uncertain resources are discovered normally.
            let document = Document::parse(&decoded.text);
            if self.cancelled.load(Ordering::Acquire) {
                state.cancel_early();
            } else {
                state.document = Some(document);
                state.source = Some(decoded.text.into());
            }
        } else {
            // The canonical source no longer matches the speculative DOM.
            // Release its resources before notifying completion; a parser
            // worker may still hold an Arc after the receiver wakes.
            state.cancel_early();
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

    fn complete_final(parser: &NavigationStream, mut response: FetchResponse) -> FetchResponse {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let pointer = response.body.as_ptr();
        loop {
            match parser.submit_final_response(response) {
                Ok(ready) => {
                    let response = ready
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    assert_eq!(
                        response.body.as_ptr(),
                        pointer,
                        "final body allocation is moved"
                    );
                    return response;
                }
                Err(parked) => response = *parked,
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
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
        let preview = prepared
            .preview_image_exact(&image)
            .expect("exact preview pixels");
        let adopted = prepared
            .take_image(&image, ImageFormat::Png, ImageLimits::default())
            .expect("canonical decode product");
        assert!(
            Arc::ptr_eq(&preview, &adopted),
            "adoption must not copy RGBA"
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
    fn preview_content_encoding_only_allows_known_single_decoders() {
        let header = |value: &str| Header {
            name: "content-encoding".to_owned(),
            value: value.as_bytes().to_vec(),
        };
        assert!(preview_decoded_content_encoding(&[]));
        for known in ["gzip", "br", "identity"] {
            assert!(preview_decoded_content_encoding(&[header(known)]));
        }
        for unknown in ["deflate", "x-gzip", "gzip, br", "GZIP", "compress"] {
            assert!(!preview_decoded_content_encoding(&[header(unknown)]));
        }
        assert!(!preview_decoded_content_encoding(&[
            header("gzip"),
            header("br")
        ]));
    }

    #[test]
    fn parser_executor_keeps_single_transport_worker_reading_while_html_cpu_is_held() {
        use std::io::Write as _;
        use std::time::{Duration, Instant};
        const FIRST: &[u8] = b"<!doctype html><title>Async</title><link rel=stylesheet href=/sty";
        const SECOND: &[u8] = b"le><body><p>Visible</p>";
        const TAIL: &[u8] = b"<p>End</p>";
        let worker = NetworkWorker::start_with_config(
            HttpTransport::new(FetchConfig::default()),
            NetworkWorkerConfig {
                worker_count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/doc", server.local_addr().unwrap())).unwrap();
        let parser = NavigationStream::new(
            url.clone(),
            worker.clone(),
            CookieJar::default(),
            None,
            RuntimeLimits::default(),
        );
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release_parser, parser_gate) = std::sync::mpsc::channel();
        *lock(&parser.parser_gate) = Some(TestParserGate {
            started,
            release: parser_gate,
        });
        let (send_second, second_gate) = std::sync::mpsc::channel();
        let (send_tail, tail_gate) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut doc, _) = server.accept().unwrap();
            assert_eq!(read_path(&mut doc), "/doc");
            write!(doc,"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",FIRST.len()+SECOND.len()+TAIL.len()).unwrap();
            doc.write_all(FIRST).unwrap();
            second_gate.recv_timeout(Duration::from_secs(15)).unwrap();
            doc.write_all(SECOND).unwrap();
            tail_gate.recv_timeout(Duration::from_secs(15)).unwrap();
            doc.write_all(TAIL).unwrap();
            drop(doc);
            let (mut css, _) = server.accept().unwrap();
            assert_eq!(read_path(&mut css), "/style");
            let body = b"p{color:blue}";
            write!(css,"HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
            css.write_all(body).unwrap();
        });
        let started_at = Instant::now();
        let response = worker.submit_observed(FetchRequest::get(url), Some(parser.clone()));
        wait_started.recv_timeout(Duration::from_secs(10)).unwrap();
        send_second.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&parser.mailbox).end < FIRST.len() + SECOND.len() {
            assert!(
                Instant::now() < deadline,
                "single transport worker blocked on HTML parser"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(lock(&parser.state).consumed, 0, "parser remains held");
        assert!(
            lock(&parser.state).discovery.resources.requests.is_empty(),
            "incomplete stylesheet URL must not be discovered"
        );
        let received_at = started_at.elapsed();
        release_parser.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&parser.state).discovery.resources.requests.is_empty() {
            assert!(
                Instant::now() < deadline,
                "stylesheet not discovered across token split"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(lock(&parser.state).consumed, FIRST.len() + SECOND.len());
        assert_eq!(lock(&parser.state).discovery.resources.requests.len(), 1);
        send_tail.send(()).unwrap();
        let response = response
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        let response = complete_final(&parser, response);
        assert_eq!(response.body, [FIRST, SECOND, TAIL].concat());
        let (doc, mut early) = parser.finish();
        let doc = doc.expect("canonical parsed DOM");
        let serialized = serialize_html_fragment(doc.dom(), doc.dom().document());
        assert!(serialized.contains("Visible") && serialized.contains("End"));
        assert_eq!(early.requests.len(), 1);
        let request = early.requests[0].request.clone();
        let css = early
            .claim(&request)
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(css.body, b"p{color:blue}");
        peer.join().unwrap();
        eprintln!(
            "HTML_PARSER_TRANSPORT_OVERLAP workers=1 second_chunk_before_cpu_release_ms={} split_token_discovered_before_eof=true exact_source=true duplicate_requests=0",
            received_at.as_millis()
        );
    }

    fn read_path(socket: &mut std::net::TcpStream) -> String {
        use std::io::{BufRead, BufReader};
        let mut reader = BufReader::new(socket);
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
        path
    }

    #[test]
    fn held_document_prefix_posts_ready_edge_before_http_eof() {
        use std::io::Write as _;
        use std::time::Duration;
        const PARTIAL: &[u8] = b"<!doctype html><meta charset=utf-8><body><p";
        const SECOND: &[u8] = b">Visible</p>";
        const TAIL: &[u8] = b"<p>Tail</p>";
        let (event, events) = std::sync::mpsc::channel();
        let wake = CompletionWake::new(move || {
            let _ = event.send(());
        });
        let network = NetworkWorker::start_with_config_and_wake(
            HttpTransport::with_http_proxy(FetchConfig::default(), None),
            NetworkWorkerConfig {
                worker_count: 1,
                ..Default::default()
            },
            wake.clone(),
        )
        .unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/doc", server.local_addr().unwrap())).unwrap();
        let parser = NavigationStream::new(
            url.clone(),
            network.clone(),
            CookieJar::default(),
            None,
            RuntimeLimits::default(),
        );
        let (release_second, held_second) = std::sync::mpsc::channel();
        let (release_tail, held_tail) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut doc, _) = server.accept().unwrap();
            assert_eq!(read_path(&mut doc), "/doc");
            write!(doc,"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",PARTIAL.len()+SECOND.len()+TAIL.len()).unwrap();
            doc.write_all(PARTIAL).unwrap();
            held_second.recv_timeout(Duration::from_secs(10)).unwrap();
            doc.write_all(SECOND).unwrap();
            held_tail.recv_timeout(Duration::from_secs(10)).unwrap();
            doc.write_all(TAIL).unwrap();
        });
        let handle = network.submit_observed(FetchRequest::get(url), Some(parser.clone()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while lock(&parser.state).consumed < PARTIAL.len() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(events.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        release_second.send(()).unwrap();
        // The HTTP result cannot complete while the tail is held: this event
        // must have come from real parser progress, not the transport result.
        events.recv_timeout(Duration::from_secs(5)).unwrap();
        wake.begin_drain();
        let preview = parser
            .take_preview()
            .expect("parser edge follows visible token-complete prefix");
        let serialized =
            serialize_html_fragment(preview.document.dom(), preview.document.dom().document());
        assert!(serialized.contains("Visible"));
        assert!(!serialized.contains("Tail"));
        assert!(handle.try_recv().is_err());
        release_tail.send(()).unwrap();
        let response = handle
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let response = complete_final(&parser, response);
        assert_eq!(response.body, [PARTIAL, SECOND, TAIL].concat());
        let document = parser.finish().0.expect("canonical document");
        let serialized = serialize_html_fragment(document.dom(), document.dom().document());
        assert!(serialized.contains("Visible") && serialized.contains("Tail"));
        peer.join().unwrap();
        eprintln!("PIPELINE_READY_PREFIX actual_http_tail_held=true exact_ready_before_event=true");
    }

    #[test]
    fn held_final_parser_wakes_after_canonical_response_is_ready() {
        use std::time::Duration;
        let (event, events) = std::sync::mpsc::channel();
        let wake = CompletionWake::new(move || {
            let _ = event.send(());
        });
        let network = NetworkWorker::start_with_config_and_wake(
            HttpTransport::with_http_proxy(FetchConfig::default(), None),
            NetworkWorkerConfig {
                worker_count: 1,
                ..Default::default()
            },
            wake.clone(),
        )
        .unwrap();
        let response = html(
            b"<meta charset=utf-8><p>Canonical</p>",
            "text/html; charset=utf-8",
        );
        let pointer = response.body.as_ptr();
        let parser = stream(&network, &response);
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release_cpu, wait_release) = std::sync::mpsc::channel();
        *lock(&parser.final_parser_gate) = Some(TestParserGate {
            started,
            release: wait_release,
        });
        let ready = parser.submit_final_response(response).unwrap();
        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(ready.try_recv().is_err());
        assert_eq!(events.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        release_cpu.send(()).unwrap();
        events.recv_timeout(Duration::from_secs(5)).unwrap();
        wake.begin_drain();
        let response = ready
            .try_recv()
            .expect("EOF parser event follows ready response");
        assert_eq!(response.body.as_ptr(), pointer);
        let document = parser.finish().0.expect("canonical document");
        assert!(
            serialize_html_fragment(document.dom(), document.dom().document())
                .contains("Canonical")
        );
        eprintln!("PIPELINE_READY_EOF exact_ready_before_event=true");
    }

    #[test]
    fn held_css_preparation_wakes_only_after_exact_product_is_available() {
        use std::time::Duration;
        let (event, events) = std::sync::mpsc::channel();
        let wake = CompletionWake::new(move || {
            let _ = event.send(());
        });
        let prepared = PreparedResources::with_wake(wake.clone());
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        lock(&prepared.0).gate = Some(Arc::new(TestPreparationGate {
            kind: ResourceKind::Css,
            started,
            release: Mutex::new(wait_release),
        }));
        let response = html(b"body{color:blue}", "text/css");
        prepared
            .observer(ResourceKind::Css, RuntimeLimits::default())
            .unwrap()
            .on_response(&response);
        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(events.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        assert_eq!(prepared.ready_counts(), (0, 0, 0));
        release.send(()).unwrap();
        events.recv_timeout(Duration::from_secs(5)).unwrap();
        wake.begin_drain();
        assert_eq!(prepared.ready_counts(), (1, 0, 0));
        assert!(prepared.take_css(&response).is_some());
        eprintln!("PIPELINE_READY_CSS exact_product_before_event=true");
    }

    #[test]
    fn final_html_cpu_never_blocks_single_transport_worker_or_clones_body() {
        use std::io::Write as _;
        use std::time::{Duration, Instant};
        let worker = NetworkWorker::start_with_config(
            HttpTransport::new(FetchConfig::default()),
            NetworkWorkerConfig {
                worker_count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/doc", server.local_addr().unwrap())).unwrap();
        let parser = NavigationStream::new(
            url.clone(),
            worker.clone(),
            CookieJar::default(),
            None,
            RuntimeLimits::default(),
        );
        let body = format!(
            "<!doctype html><meta charset=utf-8><title>Final</title><body>{}<p>End</p>",
            "<p>中文</p>".repeat(3000)
        )
        .into_bytes();
        let expected_len = body.len();
        let peer = std::thread::spawn(move || {
            for (path, mime, bytes) in [
                ("/doc", "text/html; charset=utf-8", body.as_slice()),
                ("/next", "text/plain", b"Independent"),
            ] {
                let (mut socket, _) = server.accept().unwrap();
                assert_eq!(read_path(&mut socket), path);
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
                socket.write_all(bytes).unwrap();
            }
        });
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        *lock(&parser.final_parser_gate) = Some(TestParserGate {
            started,
            release: wait_release,
        });
        let response = worker
            .submit_observed(FetchRequest::get(url.clone()), Some(parser.clone()))
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let pointer = response.body.as_ptr();
        assert_eq!(response.body.len(), expected_len);
        let ready = parser.submit_final_response(response).unwrap();
        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(parser.source().is_none());
        let began = Instant::now();
        let second = worker
            .submit(FetchRequest::get(url.join("/next").unwrap()))
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(second.body, b"Independent");
        let independent_http_ms = began.elapsed().as_millis();
        assert!(
            ready.try_recv().is_err(),
            "final HTML CPU still deliberately held"
        );
        release.send(()).unwrap();
        let response = ready.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(response.body.as_ptr(), pointer);
        assert_eq!(response.body.len(), expected_len);
        let completed = parser.finish().0.expect("canonical final parsed DOM");
        let serialized = serialize_html_fragment(completed.dom(), completed.dom().document());
        assert_eq!(serialized.matches("中文").count(), 3000);
        assert!(serialized.contains("<p>End</p>"));
        peer.join().unwrap();
        eprintln!(
            "FINAL_HTML_TRANSPORT_OVERLAP bytes={expected_len} independent_http_ms={independent_http_ms} exact_body_allocation=true exact_dom=true"
        );
    }

    #[test]
    fn final_parser_cancellation_releases_only_matching_queued_body_and_slots() {
        let worker = worker();
        let response = html(b"<p>One", "text/html");
        let other_response = html(b"<p>Two", "text/html");
        let first = stream(&worker, &response);
        let second = stream(&worker, &other_response);
        let pool = ParserPool {
            queue: Arc::new((Mutex::new(ParserQueue::default()), Condvar::new())),
        };
        assert!(pool.schedule(Arc::downgrade(&first)));
        assert!(pool.schedule(Arc::downgrade(&second)));
        let discarded = pool
            .schedule_final(Arc::downgrade(&first), response)
            .unwrap();
        let retained_bytes = other_response.body.len();
        let retained = pool
            .schedule_final(Arc::downgrade(&second), other_response)
            .unwrap();
        assert_eq!(lock(&pool.queue.0).reserved, 4);
        let (event, events) = std::sync::mpsc::channel();
        let wake = CompletionWake::new(move || {
            let _ = event.send(());
        });
        lock(&pool.queue.0).waiting_wake = Some(wake.clone());
        pool.cancel_queued(&Arc::downgrade(&first));
        assert_eq!(events.try_recv(), Ok(()));
        wake.begin_drain();
        pool.cancel_queued(&Arc::downgrade(&first));
        assert_eq!(events.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        let queue = lock(&pool.queue.0);
        assert_eq!(queue.reserved, 2);
        assert_eq!(queue.final_bytes, retained_bytes);
        assert_eq!(queue.jobs.len(), 2);
        assert_eq!(
            discarded.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
        assert_eq!(
            retained.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
    }

    #[test]
    fn final_parser_byte_cap_retries_original_response_and_cancel_never_commits() {
        use std::time::Duration;
        let full = ParserPool {
            queue: Arc::new((
                Mutex::new(ParserQueue {
                    final_bytes: MAX_FINAL_PARSE_BYTES,
                    ..Default::default()
                }),
                Condvar::new(),
            )),
        };
        let response = html(
            b"<meta charset=utf-8><p>Cancelled</p>",
            "text/html; charset=utf-8",
        );
        let pointer = response.body.as_ptr();
        let rejected = full.schedule_final(Weak::new(), response).unwrap_err();
        assert_eq!(rejected.body.as_ptr(), pointer);
        assert!(lock(&full.queue.0).jobs.is_empty());
        let worker = worker();
        let parser = stream(&worker, &rejected);
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        *lock(&parser.final_parser_gate) = Some(TestParserGate {
            started,
            release: wait_release,
        });
        let ready = parser.submit_final_response(*rejected).unwrap();
        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
        parser.cancel_speculation();
        release.send(()).unwrap();
        let response = ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(response.body.as_ptr(), pointer);
        assert!(parser.source().is_none());
        assert!(parser.finish().0.is_none());
    }

    #[test]
    fn parser_queue_bounds_and_cancelled_navigation_never_publish_late_prefix() {
        use std::time::{Duration, Instant};
        let full = ParserPool {
            queue: Arc::new((
                Mutex::new(ParserQueue {
                    reserved: MAX_STREAM_PARSER_JOBS,
                    ..Default::default()
                }),
                Condvar::new(),
            )),
        };
        assert!(!full.schedule(Weak::new()));
        assert!(lock(&full.queue.0).jobs.is_empty());
        let worker = worker();
        let response = html(b"<p>replacement", "text/html; charset=utf-8");
        let parser = stream(&worker, &response);
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        *lock(&parser.parser_gate) = Some(TestParserGate {
            started,
            release: gate,
        });
        let mut body = b"<img src=/never>".to_vec();
        body.resize(MAX_STREAM_PARSER_PREFIX + 4096, b' ');
        parser.on_body(&response.final_url, 200, &response.headers, &body);
        wait_started.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(lock(&parser.mailbox).end, MAX_STREAM_PARSER_PREFIX);
        parser.cancel_speculation();
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&parser.mailbox).scheduled {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        parser.on_response(&response);
        let _response = complete_final(&parser, response);
        assert!(parser.source().is_none());
        assert!(parser.finish().0.is_none());
        assert!(lock(&parser.state).discovery.resources.requests.is_empty());
        assert_eq!(lock(&parser.mailbox).pending, [] as [u8; 0]);
        eprintln!(
            "HTML_PARSER_CANCEL exact_cap={MAX_STREAM_PARSER_PREFIX} stale_resources=0 stale_document=false"
        );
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
            let _response = complete_final(&parser, response);
            let (doc, _) = parser.finish();
            let doc = doc.expect("streamed DOM");
            assert!(serialize_html_fragment(doc.dom(), doc.dom().document()).contains(expected));
        }
    }

    #[test]
    fn tentative_late_meta_restart_reuses_only_verified_ascii_prefix_resources() {
        let worker = worker();
        let ascii = format!(
            "<!doctype html><head><link rel=stylesheet href=/sheet><script defer src=/code></script><!--{}-->",
            "x".repeat(1400)
        );
        let prefix = format!("{ascii}<!--春--><script defer src='/中文'></script>");
        let body = format!("{prefix}<meta charset=utf-8></head><body><p>中文</p>");
        let response = html(body.as_bytes(), "text/html");
        let parser = stream(&worker, &response);
        parser.on_body(
            &response.final_url,
            200,
            &response.headers,
            prefix.as_bytes(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let state = lock(&parser.state);
            if state.consumed >= prefix.len() {
                assert_eq!(
                    state.tentative_ascii_prefix,
                    TentativeAsciiPrefix::Closed(ascii.len() + 4)
                );
                assert_eq!(state.discovery.resources.requests.len(), 2);
                assert!(
                    state
                        .discovery
                        .resources
                        .requests
                        .iter()
                        .all(|request| matches!(request.request.url.path(), "/sheet" | "/code"))
                );
                assert!(!state.preview_eligible);
                break;
            }
            drop(state);
            assert!(
                std::time::Instant::now() < deadline,
                "tentative prefix not consumed"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        parser.on_response(&response);
        let response = complete_final(&parser, response);
        let (document, early) = parser.finish();
        let document = document.expect("new canonical parsed DOM");
        assert!(
            serialize_html_fragment(document.dom(), document.dom().document()).contains("中文")
        );
        assert_eq!(early.requests.len(), 2);
        assert!(
            early
                .requests
                .iter()
                .all(|request| matches!(request.request.url.path(), "/sheet" | "/code"))
        );
        let canonical =
            decode_html_document_bytes(&response.body, &HtmlDecodeOptions::default()).unwrap();
        assert_eq!(canonical.source, HtmlEncodingSource::Meta);
        assert_eq!(canonical.text, body);
    }

    #[test]
    fn ordinary_legacy_fallback_still_discovers_ascii_head_before_eof() {
        let worker = worker();
        let prefix = format!(
            "<!doctype html><head><link rel=stylesheet href=/sheet><!--{}--></head><body>",
            "x".repeat(1400)
        );
        let mut body = prefix.as_bytes().to_vec();
        body.extend_from_slice(b"<p>price \x80</p>");
        let response = html(&body, "text/html");
        let parser = stream(&worker, &response);
        parser.on_body(
            &response.final_url,
            200,
            &response.headers,
            prefix.as_bytes(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let state = lock(&parser.state);
            if state.consumed >= prefix.len() {
                assert_eq!(
                    state.tentative_ascii_prefix,
                    TentativeAsciiPrefix::Open(prefix.len())
                );
                assert_eq!(state.discovery.resources.requests.len(), 1);
                assert_eq!(
                    state.discovery.resources.requests[0].request.url.path(),
                    "/sheet"
                );
                break;
            }
            drop(state);
            assert!(
                std::time::Instant::now() < deadline,
                "legacy prefix not consumed before EOF"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        parser.on_response(&response);
        let _response = complete_final(&parser, response);
        let (document, early) = parser.finish();
        let document = document.expect("unchanged legacy DOM");
        assert!(
            serialize_html_fragment(document.dom(), document.dom().document()).contains("price €")
        );
        assert_eq!(early.requests.len(), 1);
    }

    #[test]
    fn late_meta_restart_rejects_unverified_replacement_prefix() {
        let worker = worker();
        let old = format!("<link rel=stylesheet href=/old><!--{}-->", "x".repeat(1400));
        let body = format!("{}<meta charset=utf-8><p>中文", old.replace("/old", "/new"));
        let response = html(body.as_bytes(), "text/html");
        let parser = stream(&worker, &response);
        parser.on_body(&response.final_url, 200, &response.headers, old.as_bytes());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let state = lock(&parser.state);
            if state.consumed >= old.len() {
                assert_eq!(state.discovery.resources.requests.len(), 1);
                break;
            }
            drop(state);
            assert!(
                std::time::Instant::now() < deadline,
                "old prefix not consumed"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        parser.on_response(&response);
        let _response = complete_final(&parser, response);
        let (document, early) = parser.finish();
        assert!(document.is_none());
        assert!(early.requests.is_empty());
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
            let _response = complete_final(&parser, response);
            let (doc, early) = parser.finish();
            assert!(doc.is_some());
            assert!(early.requests.is_empty());
        }
    }

    #[test]
    fn changed_source_is_discarded_and_dropping_the_navigation_cancels_unclaimed_work() {
        // Keep the discovered transfer genuinely pending until navigation
        // cancellation. A closed port can finish before the parser observes
        // the replacement, so it does not test unclaimed *work* reliably.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let worker = NetworkWorker::start_with_config(
            HttpTransport::with_http_proxy(FetchConfig::default(), None),
            NetworkWorkerConfig {
                worker_count: 2,
                ..NetworkWorkerConfig::default()
            },
        )
        .unwrap();
        let mut response = html(b"<p>replacement", "text/html; charset=utf-8");
        let url = Url::parse(&format!("http://{}/doc", listener.local_addr().unwrap())).unwrap();
        response.requested_url = url.clone();
        response.final_url = url.clone();
        response.redirect_chain = vec![url];
        let parser = stream(&worker, &response);
        parser.on_body(&response.final_url, 200, &response.headers, b"<img src=/x>");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let cancel = loop {
            if let Some(request) = lock(&parser.state).discovery.resources.requests.first() {
                break request.handle.cancellation_token();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "prefix did not discover image"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        parser.on_response(&response);
        let _response = complete_final(&parser, response);
        assert!(parser.source().is_none());
        assert!(parser.finish().0.is_none());
        assert!(
            cancel.is_cancelled(),
            "invalid final source cancels speculation before completion"
        );
        assert!(lock(&parser.state).discovery.resources.requests.is_empty());
        drop(parser);
        assert!(cancel.is_cancelled());
        drop(listener);
    }
}
