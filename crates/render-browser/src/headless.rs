//! Offscreen page runner for auditing real pages without a display server.
//!
//! The session owns one [`Page`] plus the browser resource loaders: external
//! stylesheets, classic and module scripts, images, webfonts, `fetch()` and
//! dynamic `import()`. The calling thread drives the page loop and publishes
//! script-initiated transfers from a bounded set of background requests.
//!
//! Rendering happens through [`render_core::document::Document::render_with_interaction_and_transitions_and_frames`]
//! on a snapshot of the page DOM. The returned raster surface is already in
//! device pixels: layout and script geometry stay in CSS pixels and
//! `DocumentRenderOptions::device_scale` converts only the paint pass.
//!
//! This module deliberately contains no window, graphics-surface or input
//! dependency. The only I/O is HTTP(S)/file reads and the caller's PNG write.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::struct_excessive_bools,
    reason = "viewport/DPR values are small positive finite numbers, and the bools are independent pipeline stage flags"
)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use render_core::css::computed::ComputedStyle;
use render_core::css::selector::InteractionState;
use render_core::css::transition::TransitionState;
use render_core::document::{
    DocumentBackends, DocumentLimits, DocumentRenderOptions, DocumentRenderOutput,
    ExternalStyleSheetKey, ExternalStyleSheets,
};
use render_core::dom::{NodeId, NodeKind};
use render_core::event_loop::TaskId;
use render_core::html::{HtmlDecodeOptions, decode_html_bytes, decode_html_document_bytes};
use render_core::image::{
    ImageLimits, ImageResourceKey, ImageResources, ImageSelectionContext, ImageSource,
};
use render_core::import_map::ImportMap;
use render_core::interaction::{FormEnctype, FormMethod, plan_form_submission};
use render_core::js::{
    DocumentReadyState, DynamicModuleUnit, ElementRect, FetchCredentials, FormSubmissionRequest,
    HistoryRequest, InlineModuleSource, JsError, NestedScriptAudit, PendingFetch,
};
use render_core::layout::{LayoutOptions, PhysicalSize};
use render_core::module_graph::{ModuleGraph, module_key};
use render_core::navigation::{HistoryBehavior, HistoryEntry, NavigationLimits, SessionHistory};
use render_core::page::{Page, PageDomEvent, PageJob, PageOptions};
use render_core::paint::{CompositorCache, Surface};
use render_core::script::ScriptDiscoveryLimits;
use render_net::{
    BatchOptions, CancelToken, CookieJar, DEFAULT_PER_ORIGIN_CONCURRENCY, FetchConfig,
    FetchRequest, FetchResult, HttpMethod, HttpProxyConfig, HttpTransport, Url,
};

use crate::cors;
use crate::font_backend::SystemFontBackend;
use crate::font_faces::{
    DocumentFontLoader, FontFetchPlan, SystemFontFaceInstaller, apply_font_batch,
};
use crate::images::{
    ImageFetchPlan, ImageResourceDiagnosticCode, LazyImageViewport, admit_image_batch,
    apply_image_batch_prepared, plan_images_with_styles_and_context,
};
use crate::pipeline::{EarlyResources, NavigationStream, ResourceKind};
use crate::resources::{
    StylesheetFetchPlan, StylesheetResourceDiagnostic, apply_stylesheet_batch_prepared,
    plan_external_style_sheets,
};
use crate::scripts::{
    SCRIPT_ACCEPT, ScriptBatchPreparation, ScriptResourceDiagnostic, ScriptResourceSeverity,
    plan_classic_scripts, plan_unstarted_classic_scripts, prepare_script_sources_with_resources,
};
use render_core::document::Document;
use render_net::NetworkWorker;

/// Maximum outer resource/pump cycles before the runner reports a timeout.
const MAX_SETTLE_CYCLES: usize = 4_096;
/// Turns drained by one ordinary page pump.
const PAGE_TURN_BUDGET: usize = 64;
/// Turns drained while executing one prepared classic-script batch.
const SCRIPT_BATCH_TURN_BUDGET: usize = 1_024;
/// Wall-clock slice for draining one prepared classic-script batch.
const SCRIPT_BATCH_TIME_BUDGET: Duration = Duration::from_millis(500);
/// A page timer may keep the runner alive up to the `--wait-ms` deadline; one
/// sleep is capped so a new earlier wake-up (a meta refresh) is noticed.
const MAX_TIMER_SLEEP: Duration = Duration::from_secs(5);
/// Upper bound on source bytes accepted for one page transfer.
const MAX_PAGE_BYTES: usize = 32 * 1024 * 1024;
/// Same-tab navigations a script or a `<meta http-equiv="refresh">` may cause
/// before the runner stops following redirects.
const MAX_NAVIGATIONS: usize = 10;
/// Render/apply rounds after the settle loop, so resources discovered by the
/// final frame still reach that frame.
const MAX_FINAL_RENDER_PASSES: usize = 4;

/// Inputs for one offscreen page load.
#[derive(Clone, Debug)]
pub struct HeadlessOptions {
    /// Page URL or local `file:` URL.
    pub url: Url,
    /// Layout viewport width in CSS pixels.
    pub viewport_width: u32,
    /// Layout viewport height in CSS pixels.
    pub viewport_height: u32,
    /// Device pixel ratio used by the paint pass.
    pub device_scale: f32,
    /// Maximum wall-clock time spent loading and settling.
    pub wait: Duration,
    /// Explicit HTTP proxy (`host:port` or `http://host:port`), or `direct`.
    pub proxy: Option<String>,
    /// Retain the serialized DOM in the report.
    pub dump_dom: bool,
    /// Report viewport-projected CSSOM client rectangles instead of raw layout boxes.
    pub client_geometry: bool,
    /// Offscreen WPT comparison capture, using an explicit loopback-only proxy.
    /// Ordinary headless settlement and health format are unchanged.
    pub wpt_reftest: bool,
    /// Actual WPT crash-test load/paint checkpoint, including test-wait.
    pub wpt_crashtest: bool,
    /// Optional unique DOM result node written by the standard WPT vendor
    /// reporter after the real harness completion callback.
    pub wpt_harness_report: Option<String>,
}

impl HeadlessOptions {
    fn wpt_audit(&self) -> bool {
        self.wpt_reftest || self.wpt_crashtest || self.wpt_harness_report.is_some()
    }
}

impl Default for HeadlessOptions {
    fn default() -> Self {
        Self {
            url: Url::parse("about:blank").expect("about:blank is a valid URL"),
            viewport_width: 1_180,
            viewport_height: 780,
            device_scale: 1.0,
            wait: Duration::from_secs(10),
            proxy: None,
            dump_dom: false,
            client_geometry: false,
            wpt_reftest: false,
            wpt_crashtest: false,
            wpt_harness_report: None,
        }
    }
}

/// One element's border box in CSS pixels, for geometry JSON.
#[derive(Clone, Debug)]
pub struct HeadlessGeometry {
    pub node: u64,
    pub tag: String,
    pub id: Option<String>,
    pub class: Option<String>,
    /// Zero-based element-only ordinal path; included in client diagnostics.
    pub dom_path: Option<Vec<usize>>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Counters and dimensions for one completed run.
#[derive(Clone, Debug)]
pub struct HeadlessHealth {
    pub url: Url,
    pub final_url: Url,
    pub ready_state: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub device_scale: f32,
    pub surface_width: u32,
    pub surface_height: u32,
    pub dom_elements: usize,
    pub boxes: usize,
    pub display_items: usize,
    pub stylesheets_loaded: usize,
    pub css_errors: usize,
    pub css_warnings: usize,
    pub scripts_queued: usize,
    pub scripts_executed: usize,
    pub scripts_failed: usize,
    pub scripts_threw: usize,
    pub images_loaded: usize,
    pub images_failed: usize,
    pub fonts_loaded: usize,
    pub font_failures: usize,
    pub page_fetches: usize,
    /// Same-tab navigations followed beyond the initial document.
    pub navigations: usize,
    pub elapsed_ms: u64,
    pub timed_out: bool,
}

/// A completed offscreen run.
pub struct HeadlessReport {
    pub health: HeadlessHealth,
    /// Final composited raster, already scaled by the device pixel ratio.
    pub surface: Surface,
    pub geometry: Vec<HeadlessGeometry>,
    /// Whether geometry is viewport-relative, including CSS transforms.
    pub client_geometry: bool,
    /// Serialized DOM when [`HeadlessOptions::dump_dom`] was set.
    pub dom_html: Option<String>,
    /// Strict audit-only evidence. An ordinary headless health object retains
    /// exactly its existing fields.
    pub reftest_evidence: Option<ReftestEvidence>,
    /// Native child execution trace, only for explicit harness audits.
    pub nested_script_audit: Option<NestedScriptAudit>,
}

#[derive(Clone, Debug)]
pub struct ReftestEvidence {
    pub harness: bool,
    pub crashtest: bool,
    pub load_and_paint_checkpoint: bool,
    /// Counts genuine completed prepared script tasks, including inline scripts.
    pub completed_script_tasks: usize,
    pub rendered_event_dispatched: bool,
    pub waiting: bool,
    pub diagnostics: usize,
    pub document_errors: usize,
    pub blocked_file_fonts: usize,
}

impl HeadlessReport {
    /// Renders the health and geometry counters as a single JSON object.
    #[must_use]
    pub fn health_json(&self) -> String {
        use std::fmt::Write as _;
        let health = &self.health;
        let mut json = String::new();
        let _ = write!(
            json,
            "{{\"url\":{},\"final_url\":{},\"ready_state\":{},\
             \"viewport\":{{\"width\":{},\"height\":{},\"dpr\":{}}},\
             \"surface\":{{\"width\":{},\"height\":{}}},\
             \"dom_elements\":{},\"boxes\":{},\"display_items\":{},\
             \"stylesheets_loaded\":{},\"css_errors\":{},\"css_warnings\":{},\
             \"scripts_queued\":{},\"scripts_executed\":{},\"scripts_failed\":{},\"scripts_threw\":{},\
             \"images_loaded\":{},\"images_failed\":{},\
             \"fonts_loaded\":{},\"font_failures\":{},\"page_fetches\":{},\
             \"navigations\":{},\"elapsed_ms\":{},\"timed_out\":{},\"geometry\":[",
            json_string(health.url.as_str()),
            json_string(health.final_url.as_str()),
            json_string(&health.ready_state),
            health.viewport_width,
            health.viewport_height,
            health.device_scale,
            health.surface_width,
            health.surface_height,
            health.dom_elements,
            health.boxes,
            health.display_items,
            health.stylesheets_loaded,
            health.css_errors,
            health.css_warnings,
            health.scripts_queued,
            health.scripts_executed,
            health.scripts_failed,
            health.scripts_threw,
            health.images_loaded,
            health.images_failed,
            health.fonts_loaded,
            health.font_failures,
            health.page_fetches,
            health.navigations,
            health.elapsed_ms,
            health.timed_out,
        );
        for (index, item) in self.geometry.iter().enumerate() {
            if index > 0 {
                json.push(',');
            }
            let _ = write!(
                json,
                "{{\"node\":{},\"tag\":{},\"id\":{},\"class\":{},\
                 \"x\":{:.3},\"y\":{:.3},\"width\":{:.3},\"height\":{:.3}",
                item.node,
                json_string(&item.tag),
                item.id
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), json_string),
                item.class
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), json_string),
                item.x,
                item.y,
                item.width,
                item.height,
            );
            if let Some(path) = &item.dom_path {
                json.push_str(",\"dom_path\":[");
                for (index, ordinal) in path.iter().enumerate() {
                    if index > 0 {
                        json.push(',');
                    }
                    let _ = write!(json, "{ordinal}");
                }
                json.push(']');
            }
            json.push('}');
        }
        json.push(']');
        if self.client_geometry {
            json.push_str(",\"geometry_space\":\"client\"");
        }
        if let Some(evidence) = &self.reftest_evidence {
            let _ = write!(
                json,
                ",\"{}\":{{\"rendered_event_dispatched\":{},\"waiting\":{},\"diagnostics\":{},\"document_errors\":{},\"blocked_file_fonts\":{}}}",
                if evidence.harness {
                    "testharness_evidence"
                } else if evidence.crashtest {
                    "crashtest_evidence"
                } else {
                    "reftest_evidence"
                },
                evidence.rendered_event_dispatched,
                evidence.waiting,
                evidence.diagnostics,
                evidence.document_errors,
                evidence.blocked_file_fonts
            );
            if evidence.crashtest {
                let _ = write!(
                    json,
                    ",\"crashtest_load_and_paint_checkpoint\":{},\"crashtest_completed_script_tasks\":{}",
                    evidence.load_and_paint_checkpoint, evidence.completed_script_tasks
                );
            }
        }
        if let Some(audit) = &self.nested_script_audit {
            append_nested_script_audit_json(&mut json, audit);
        }
        json.push('}');
        json
    }
}

fn append_nested_script_audit_json(json: &mut String, audit: &NestedScriptAudit) {
    use std::fmt::Write as _;
    let _ = write!(
        json,
        ",\"nested_script_audit\":{{\"truncated\":{},\"records\":[",
        audit.truncated
    );
    for (index, record) in audit.records.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        let _ = write!(
            json,
            "{{\"document\":{},\"script\":{},\"status\":{},\"failure_phase\":{},\"error_type\":{}}}",
            json_string(record.document.as_str()),
            json_string(record.script.as_str()),
            json_string(record.status),
            record
                .failure_phase
                .map_or_else(|| "null".to_owned(), json_string),
            record
                .error_type
                .map_or_else(|| "null".to_owned(), json_string)
        );
    }
    json.push_str("]}");
}

/// Runs one page to settlement and returns its offscreen raster.
///
/// # Errors
///
/// Returns a human-readable error for an unsupported URL scheme, a navigation
/// transfer failure, or a document that cannot be decoded as HTML.
pub fn run_headless(options: HeadlessOptions) -> Result<HeadlessReport, String> {
    HeadlessSession::new(options)?.run()
}

/// Encodes a raster surface as an RGBA PNG.
///
/// # Errors
///
/// Returns the I/O or encoder error.
pub fn write_surface_png(surface: &Surface, path: &Path) -> io::Result<()> {
    use image_codec::ImageEncoder as _;
    let mut rgba = Vec::with_capacity(surface.pixels().len() * 4);
    for pixel in surface.pixels() {
        rgba.extend_from_slice(&[pixel.red, pixel.green, pixel.blue, pixel.alpha]);
    }
    image_codec::codecs::png::PngEncoder::new(fs::File::create(path)?)
        .write_image(
            &rgba,
            surface.width(),
            surface.height(),
            image_codec::ExtendedColorType::Rgba8,
        )
        .map_err(|error| io::Error::other(error.to_string()))
}

// Keep the initiating document's policy with the response until settlement.
type PageFetchResult = Result<(cors::Policy, render_net::FetchResponse), render_net::FetchError>;

/// Keep at most one HTTP/1.1 origin's worth of response bodies alive, including
/// completed transfers waiting for earlier cookies to be committed. A session
/// may host many documents, each with its own fetch id namespace.
struct PageFetchQueue {
    waiting: VecDeque<PendingFetch>,
    active: VecDeque<PageFetch>,
    sender: mpsc::Sender<(u64, PageFetchResult)>,
    receiver: mpsc::Receiver<(u64, PageFetchResult)>,
    cancel: CancelToken,
}

impl Default for PageFetchQueue {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            waiting: VecDeque::new(),
            active: VecDeque::new(),
            sender,
            receiver,
            cancel: CancelToken::default(),
        }
    }
}

impl PageFetchQueue {
    /// Cookie writes (including redirect hops) are committed in submission
    /// order. Independent responses can pass an earlier stalled connection.
    fn take_ready(&mut self, wait: Duration) -> Option<(u64, PageFetchResult)> {
        if self.active.is_empty() {
            return None;
        }
        let mut delay = wait;
        loop {
            if let Some(index) = self.active.iter().enumerate().position(|(i, fetch)| {
                fetch.result.as_ref().is_some_and(|result| {
                    i == 0
                        || fetch.credentials == FetchCredentials::Omit
                        || !result.as_ref().is_ok_and(|(_, response)| {
                            response
                                .headers
                                .iter()
                                .chain(response.redirects.iter().flat_map(|hop| &hop.headers))
                                .any(|header| header.name.eq_ignore_ascii_case("set-cookie"))
                        })
                })
            }) {
                let fetch = self.active.remove(index)?;
                return Some((fetch.id, fetch.result?));
            }
            let (id, result) = self.receiver.recv_timeout(delay).ok()?;
            self.active.iter_mut().find(|fetch| fetch.id == id)?.result = Some(result);
            delay = Duration::ZERO;
        }
    }
}

impl Drop for PageFetchQueue {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct PageFetch {
    id: u64,
    credentials: FetchCredentials,
    result: Option<PageFetchResult>,
}

struct HeadlessSession {
    options: HeadlessOptions,
    page: Page,
    page_options: PageOptions,
    base_url: Url,
    history: SessionHistory,
    traversals: VecDeque<isize>,
    transport: HttpTransport,
    network: Option<NetworkWorker>,
    early: EarlyResources,
    fetch_queue: PageFetchQueue,
    cookies: CookieJar,
    style_sheets: ExternalStyleSheets,
    attempted_styles: HashSet<ExternalStyleSheetKey>,
    images: ImageResources,
    attempted_images: HashSet<ImageResourceKey>,
    started_scripts: HashSet<NodeId>,
    script_origins: HashMap<TaskId, ScriptOrigin>,
    import_map: ImportMap,
    fonts: Arc<SystemFontBackend>,
    font_loader: Arc<DocumentFontLoader>,
    geometry_host: crate::geometry::GeometryHandle,
    attempted_fonts: HashSet<Url>,
    transitions: TransitionState,
    last_render: Option<DocumentRenderOutput>,
    computed_styles: BTreeMap<NodeId, ComputedStyle>,
    last_geometry: BTreeMap<u64, ElementRect>,
    rendered_revision: Option<u64>,
    needs_render: bool,
    initial_script_scan_done: bool,
    dom_content_loaded: bool,
    load_fired: bool,
    reftest_rendered_event_dispatched: bool,
    styles_pending: bool,
    scripts_pending: bool,
    images_pending: bool,
    fonts_pending: bool,
    scroll_x: f32,
    scroll_y: f32,
    stylesheets_loaded: usize,
    css_errors: usize,
    css_warnings: usize,
    scripts_queued: usize,
    scripts_executed: usize,
    completed_script_tasks: usize,
    script_load_errors: usize,
    script_runtime_errors: usize,
    images_loaded: usize,
    image_errors: usize,
    fonts_loaded: usize,
    font_failures: usize,
    page_fetches: usize,
    navigations: usize,
    navigation_limit_reached: bool,
    fired_meta_refresh: Option<(NodeId, String)>,
    created_at: Instant,
    document_started_at: Instant,
    deadline: Instant,
}

impl HeadlessSession {
    #[allow(
        clippy::too_many_lines,
        reason = "bootstrap initializes a single coherent document/resource/geometry context before any script runs"
    )]
    fn new(options: HeadlessOptions) -> Result<Self, String> {
        if options.viewport_width == 0 || options.viewport_height == 0 {
            return Err("viewport dimensions must be non-zero".to_owned());
        }
        if !options.device_scale.is_finite() || options.device_scale <= 0.0 {
            return Err("device scale must be a positive finite number".to_owned());
        }
        if options.wpt_audit() {
            if options.wpt_reftest && options.wpt_crashtest {
                return Err("incompatible WPT capture modes".to_owned());
            }
            if let Some(id) = options.wpt_harness_report.as_deref()
                && (options.wpt_reftest
                    || options.wpt_crashtest
                    || id.is_empty()
                    || id.len() > 96
                    || !id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'))
            {
                return Err("invalid audit reporter id or incompatible capture mode".to_owned());
            }
            // All page requests (including redirected requests) traverse the
            // explicit local audit server rather than the host network.
            // The server rejects absolute requests to every other origin.
            let port = options
                .url
                .port()
                .ok_or("reftest requires a loopback port")?;
            let proxy = format!("http://127.0.0.1:{port}");
            if options.url.scheme() != "http"
                || options.url.host_str() != Some("127.0.0.1")
                || options.proxy.as_deref() != Some(proxy.as_str())
            {
                return Err("reftest requires the explicit same-origin loopback proxy".to_owned());
            }
        }
        let transport = build_transport(options.proxy.as_deref())?;
        let mut cookies = CookieJar::default();
        let mut network = None;
        let (document, final_url, early, nested_allowed) = load_document(
            &transport,
            &mut network,
            &mut cookies,
            &DocumentLoad::get(options.url.clone()),
        )?;
        let mut initial = HistoryEntry::new(final_url.clone());
        initial.document = Some(0);
        let history = SessionHistory::new(initial, NavigationLimits::default())
            .map_err(|error| error.to_string())?;
        let fonts = Arc::new(
            SystemFontBackend::load()
                .map_err(|error| format!("could not load the system font backend: {error}"))?,
        );
        let render_options = DocumentRenderOptions {
            layout: LayoutOptions {
                viewport: PhysicalSize {
                    width: options.viewport_width as f32,
                    height: options.viewport_height as f32,
                },
                ..LayoutOptions::default()
            },
            device_scale: options.device_scale,
            ..DocumentRenderOptions::default()
        };
        let page_options = PageOptions {
            runtime_limits: runtime_limits(),
            render: render_options,
            ..PageOptions::default()
        };
        let mut page = Page::from_document_unrendered(document, page_options, &final_url);
        page.runtime_mut()
            .set_nested_network_allowed(nested_allowed);
        page.runtime_mut()
            .set_nested_script_audit(options.wpt_harness_report.is_some());
        // Scripts must see the same geometry the renderer uses. Without this
        // the runtime defaults to 1024x768/DPR 1, so responsive pages sniff a
        // tablet viewport and choose the wrong markup and image variants.
        page.runtime_mut().install_viewport(
            options.viewport_width as f32,
            options.viewport_height as f32,
            0.0,
            0.0,
        );
        page.runtime_mut()
            .install_device_pixel_ratio(f64::from(options.device_scale));
        let now = Instant::now();
        let wait = options.wait;
        let font_loader = Arc::new(if options.wpt_audit() {
            DocumentFontLoader::network_only()
        } else {
            DocumentFontLoader::new()
        });
        let geometry_host = crate::geometry::GeometryHandle::new(
            Arc::clone(&fonts),
            crate::geometry::GeometryContext {
                quirks_mode: page.document().quirks_mode(),
                base_url: final_url.clone(),
                styles: ExternalStyleSheets::default(),
                images: ImageResources::default(),
                interaction: InteractionState::default(),
                transitions: TransitionState::default(),
                options: render_options,
                document_started: now,
                font_loader: Arc::clone(&font_loader),
            },
        );
        page.runtime_mut()
            .install_geometry_host(Box::new(geometry_host.clone()));
        Ok(Self {
            options,
            page,
            page_options,
            base_url: final_url,
            history,
            traversals: VecDeque::new(),
            transport,
            network,
            early,
            fetch_queue: PageFetchQueue::default(),
            cookies,
            style_sheets: ExternalStyleSheets::default(),
            attempted_styles: HashSet::new(),
            images: ImageResources::default(),
            attempted_images: HashSet::new(),
            started_scripts: HashSet::new(),
            script_origins: HashMap::new(),
            import_map: ImportMap::default(),
            fonts,
            font_loader,
            geometry_host,
            attempted_fonts: HashSet::new(),
            transitions: TransitionState::default(),
            last_render: None,
            computed_styles: BTreeMap::new(),
            last_geometry: BTreeMap::new(),
            rendered_revision: None,
            needs_render: true,
            initial_script_scan_done: false,
            dom_content_loaded: false,
            load_fired: false,
            reftest_rendered_event_dispatched: false,
            styles_pending: true,
            scripts_pending: true,
            images_pending: true,
            fonts_pending: true,
            scroll_x: 0.0,
            scroll_y: 0.0,
            stylesheets_loaded: 0,
            css_errors: 0,
            css_warnings: 0,
            scripts_queued: 0,
            scripts_executed: 0,
            completed_script_tasks: 0,
            script_load_errors: 0,
            script_runtime_errors: 0,
            images_loaded: 0,
            image_errors: 0,
            fonts_loaded: 0,
            font_failures: 0,
            page_fetches: 0,
            navigations: 0,
            navigation_limit_reached: false,
            fired_meta_refresh: None,
            created_at: now,
            document_started_at: now,
            deadline: now + wait,
        })
    }

    fn run(mut self) -> Result<HeadlessReport, String> {
        // Exhausting the cycle budget is also a timeout, even on a fast page.
        let mut timed_out = true;
        for _ in 0..MAX_SETTLE_CYCLES {
            if self.expired() {
                break;
            }
            let mut activity = false;
            activity |= self.apply_stylesheets();
            if self.expired() {
                break;
            }
            activity |= self.apply_scripts()?;
            self.sync_cookies();
            activity |= self.service_page_fetches(Duration::ZERO);
            activity |= self.service_dynamic_imports();
            activity |= self.run_page_turns(PAGE_TURN_BUDGET);
            activity |= self.apply_scroll_requests();
            self.sync_cookies();
            // A fetch resolved by `settle_fetch` can itself queue another one.
            activity |= self.service_page_fetches(Duration::ZERO);
            if self.apply_history()? {
                continue;
            }
            if let Some(load) = self.take_requested_navigation() {
                if self.expired() {
                    break;
                }
                self.navigate(&load)?;
                continue;
            }
            if self.expired() {
                break;
            }

            if self.needs_render || self.last_render.is_none() {
                self.render()?;
                activity = true;
            }
            let output = self.last_render.take();
            if let Some(output) = output.as_ref() {
                let fonts_changed = self.apply_fonts(output);
                let images_changed = self.apply_images(Some(output), false);
                if fonts_changed || images_changed {
                    self.refresh_geometry_context();
                }
                activity |= fonts_changed || images_changed;
            }
            self.last_render = output;
            activity |= self.advance_ready_state();
            match self.audit_checkpoint()? {
                Some(true) => {
                    timed_out = false;
                    break;
                }
                Some(false) => continue,
                None => {}
            }
            if activity {
                continue;
            }

            let now = Instant::now();
            if now >= self.deadline {
                break;
            }
            if self.wait_for_settle_work(now) {
                continue;
            }
            // A wait class with no runnable work is an incomplete reftest,
            // not a settled blank page. Leave timed_out true in that case.
            if !self.options.wpt_audit() {
                timed_out = false;
            }
            break;
        }

        self.finish_report(timed_out)
    }

    /// True means resources or timers provided another settle turn.
    fn wait_for_settle_work(&mut self, now: Instant) -> bool {
        let remaining = self.deadline.saturating_duration_since(now);
        let elapsed = self.document_started_at.elapsed();
        let mut wake: Option<Duration> = None;
        if let Some(next) = self.page.next_wake_deadline() {
            let delay = next.saturating_sub(elapsed);
            if delay <= remaining {
                wake = Some(delay);
            }
        }
        if let Some(delay) = self.meta_refresh_wait()
            && delay <= remaining
        {
            wake = Some(wake.map_or(delay, |current| current.min(delay)));
        }
        if !self.fetch_queue.active.is_empty() {
            self.service_page_fetches(wake.unwrap_or(remaining));
            return true;
        }
        if let Some(delay) = wake {
            std::thread::sleep(delay.min(MAX_TIMER_SLEEP));
            return true;
        }
        false
    }

    /// Some(true) is a complete audit checkpoint; Some(false) means that
    /// the `TestRendered` event was enqueued and needs another page turn.
    fn audit_checkpoint(&mut self) -> Result<Option<bool>, String> {
        if !self.options.wpt_audit() || !self.reftest_painted_and_loaded() {
            return Ok(None);
        }
        if self.options.wpt_harness_report.is_some() {
            return Ok(self.wpt_harness_report_present().then_some(true));
        }
        if !self.audit_waiting() {
            return Ok(Some(true));
        }
        if !self.reftest_rendered_event_dispatched {
            let root = self.reftest_root().ok_or("missing reftest document root")?;
            self.page
                .queue_dom_event(PageDomEvent::new(root, "TestRendered").bubbles(true))
                .map_err(|error| format!("could not dispatch TestRendered: {error}"))?;
            self.reftest_rendered_event_dispatched = true;
            return Ok(Some(false));
        }
        Ok(None)
    }

    fn finish_report(mut self, mut timed_out: bool) -> Result<HeadlessReport, String> {
        self.fetch_queue = PageFetchQueue::default();
        self.finish_rendering(timed_out)?;
        if self.options.wpt_audit() && (!self.reftest_painted_and_loaded() || self.audit_waiting())
        {
            timed_out = true;
        }
        let load_and_paint_checkpoint = self.reftest_painted_and_loaded();
        let output = self
            .last_render
            .take()
            .ok_or_else(|| "the page produced no render output".to_owned())?;
        let elapsed = self.created_at.elapsed();
        self.debug_final_replay(&output, timed_out);
        let health = self.health(&output, elapsed, timed_out);
        let reftest_evidence = self.options.wpt_audit().then(|| {
            let d = &output.diagnostics;
            ReftestEvidence {
                harness: self.options.wpt_harness_report.is_some(),
                crashtest: self.options.wpt_crashtest,
                load_and_paint_checkpoint,
                completed_script_tasks: self.completed_script_tasks,
                rendered_event_dispatched: self.reftest_rendered_event_dispatched,
                waiting: self.audit_waiting(),
                diagnostics: d.document.len()
                    + d.style_sheets.len()
                    + d.computed_styles.len()
                    + d.formatting.len()
                    + d.layout.len()
                    + d.display_list.len()
                    + d.raster.len()
                    + d.inline_svg.len(),
                document_errors: self.page.document().html_errors().len(),
                blocked_file_fonts: self.font_loader.blocked_file_sources(),
            }
        });
        let dom_html = self.options.dump_dom.then(|| {
            let dom = self.page.document().dom();
            render_core::html::serialize_html_node(dom, dom.document())
        });
        let geometry = self.geometry_json(&output);
        Ok(HeadlessReport {
            health,
            surface: output.raster.surface,
            geometry,
            client_geometry: self.options.client_geometry,
            dom_html,
            reftest_evidence,
            nested_script_audit: self.page.runtime_mut().take_nested_script_audit(),
        })
    }

    fn reftest_root(&self) -> Option<NodeId> {
        let dom = self.page.document().dom();
        dom.children(dom.document())?.iter().copied().find(|node| {
            matches!(dom.node(*node).map(render_core::dom::Node::kind),
                Some(NodeKind::Element(element)) if element.local_name == "html")
        })
    }

    fn reftest_waiting(&self) -> bool {
        let wait_class = if self.options.wpt_crashtest {
            "test-wait"
        } else {
            "reftest-wait"
        };
        self.reftest_root().is_some_and(|root| {
            self.page
                .document()
                .dom()
                .attribute(root, "class")
                .ok()
                .flatten()
                .is_some_and(|classes| classes.split_ascii_whitespace().any(|c| c == wait_class))
        })
    }

    fn audit_waiting(&self) -> bool {
        if self.options.wpt_reftest || self.options.wpt_crashtest {
            self.reftest_waiting()
        } else {
            !self.wpt_harness_report_present()
        }
    }

    fn wpt_harness_report_present(&self) -> bool {
        let Some(id) = self.options.wpt_harness_report.as_deref() else {
            return false;
        };
        let dom = self.page.document().dom();
        let mut nodes = vec![dom.document()];
        while let Some(node) = nodes.pop() {
            if dom.attribute(node, "id").ok().flatten() == Some(id) {
                return true;
            }
            if let Some(children) = dom.children(node) {
                nodes.extend(children.iter().copied());
            }
        }
        false
    }

    fn reftest_painted_and_loaded(&self) -> bool {
        self.reftest_root().is_some()
            && self.page.runtime().document_ready_state() == DocumentReadyState::Complete
            && self.load_fired
            && !self.styles_pending
            && !self.scripts_pending
            && !self.images_pending
            && !self.fonts_pending
            && !self.page.has_pending_immediate_work()
            && self.page.pending_module_load_queue_empty()
            && self.fetch_queue.active.is_empty()
            && self.fetch_queue.waiting.is_empty()
            && !self.needs_render
            && self.last_render.is_some()
            && self.rendered_revision == Some(self.page.document().dom().revision().as_u64())
    }

    /// Apply the resources the last frame discovered and re-render until a
    /// pass produces neither new resources nor page activity.
    ///
    /// A render can reveal work that only exists in the resulting tree: an
    /// image referenced by a style set the cascade just activated, a font
    /// family a late script introduced, or a navigation queued while the
    /// frame was produced. Running a bounded second phase after the settle
    /// loop keeps those from being dropped from the final frame.
    fn finish_rendering(&mut self, timed_out: bool) -> Result<(), String> {
        for _ in 0..MAX_FINAL_RENDER_PASSES {
            let revision = self.page.document().dom().revision().as_u64();
            if self.needs_render
                || self.last_render.is_none()
                || self.rendered_revision != Some(revision)
            {
                self.render()?;
            }
            let output = self.last_render.take();
            let mut applied = false;
            if let Some(output) = output.as_ref() {
                applied |= self.apply_fonts(output);
                applied |= self.apply_images(Some(output), true);
            }
            self.last_render = output;
            let mut page_activity = false;
            if !timed_out && !self.options.wpt_audit() {
                page_activity |= self.advance_ready_state();
                page_activity |= self.run_page_turns(8);
                self.sync_cookies();
                if self.apply_history()? {
                    continue;
                }
                if let Some(load) = self.take_requested_navigation()
                    && !self.expired()
                {
                    self.navigate(&load)?;
                    continue;
                }
            }
            if !applied && !page_activity {
                break;
            }
        }
        let revision = self.page.document().dom().revision().as_u64();
        if self.needs_render
            || self.last_render.is_none()
            || self.rendered_revision != Some(revision)
        {
            self.render()?;
        }
        Ok(())
    }

    /// Moves `document.cookie` writes into the HTTP jar and seeds the JS jar
    /// with the cookies that apply to the current document. The jar itself is
    /// never replaced by a navigation, so both first-party and script cookies
    /// survive to the next document.
    fn sync_cookies(&mut self) {
        let writes = self.page.runtime_mut().take_pending_cookie_writes();
        for write in writes {
            if let Err(issue) = self.cookies.set_cookie(&self.base_url, &write) {
                eprintln!("render-headless: cookie rejected: {}", issue.message);
            }
        }
        let header = self
            .cookies
            .cookie_header(&self.base_url)
            .unwrap_or_default();
        self.page.runtime_mut().set_document_cookies(&header);
    }

    fn sync_history_position(&mut self) {
        self.page
            .runtime_mut()
            .set_history_position(self.history.current_index().get(), self.history.len());
    }

    /// Apply synchronous history writes before traversing. A popstate handler
    /// can enqueue another traversal, so process at most one per pump cycle.
    fn apply_history(&mut self) -> Result<bool, String> {
        let requests = self.page.runtime_mut().take_pending_history_requests();
        if requests.is_empty() && self.traversals.is_empty() {
            return Ok(false);
        }
        let serial = self.history.current().document;
        for request in requests {
            let replace = matches!(request, HistoryRequest::Replace { .. });
            match request {
                HistoryRequest::Go { delta } => self.traversals.push_back(delta),
                HistoryRequest::Push { url, state } | HistoryRequest::Replace { url, state } => {
                    let mut entry =
                        HistoryEntry::new(Url::parse(&url).map_err(|error| error.to_string())?);
                    entry.document = serial;
                    entry.state = state;
                    if replace {
                        self.history.replace(entry)
                    } else {
                        self.history.push(entry)
                    }
                    .map_err(|error| error.to_string())?;
                }
            }
        }
        self.base_url = self.history.current().url.clone();
        self.sync_history_position();
        if let Some(delta) = self.traversals.pop_front()
            && let Some(entry) = self.history.go(delta).cloned()
        {
            if delta == 0 || entry.document != serial {
                let mut load = DocumentLoad::get(entry.url);
                load.history = HistoryBehavior::Reload;
                self.navigate(&load)?;
                return Ok(true);
            }
            self.sync_history_position();
            self.base_url = entry.url;
            if let Err(error) = self
                .page
                .traverse_same_document(&self.base_url, entry.state.as_deref())
            {
                self.script_runtime_errors += 1;
                eprintln!("render-headless: popstate dispatch failed: {error}");
            }
        }
        self.refresh_geometry_context();
        self.needs_render = true;
        Ok(true)
    }

    /// The newest navigation requested by page script or a due meta refresh.
    fn take_requested_navigation(&mut self) -> Option<DocumentLoad> {
        if self.navigation_limit_reached {
            let _ = self.page.runtime_mut().take_pending_navigations();
            let _ = self.page.runtime_mut().take_pending_form_submissions();
            return None;
        }
        let navigations = self.page.runtime_mut().take_pending_navigations();
        if let Some(request) = navigations.into_iter().next_back() {
            match Url::parse(&request.url) {
                Ok(url) => {
                    let mut load = DocumentLoad::get(url);
                    if request.replace {
                        load.history = HistoryBehavior::Replace;
                    }
                    return Some(load);
                }
                Err(error) => {
                    eprintln!(
                        "render-headless: ignoring invalid script navigation URL {:?}: {error}",
                        request.url
                    );
                }
            }
        }
        let submissions = self.page.runtime_mut().take_pending_form_submissions();
        if let Some(request) = submissions.into_iter().next_back()
            && let Some(load) = self.form_navigation(&request)
        {
            return Some(load);
        }
        self.meta_refresh_request()
    }

    fn form_navigation(&self, request: &FormSubmissionRequest) -> Option<DocumentLoad> {
        let dom = self.page.document().dom();
        if !form_submission_is_same_tab(dom, request.form, request.submitter) {
            return None;
        }
        let submitter = request.submitter.unwrap_or(request.form);
        let plan = match plan_form_submission(dom, submitter, &self.base_url) {
            Ok(plan) => plan,
            Err(error) => {
                eprintln!("render-headless: form submission ignored: {error}");
                return None;
            }
        };
        match (plan.method, plan.enctype) {
            (FormMethod::Get, _) => Some(DocumentLoad::get(plan.target)),
            (FormMethod::Post, FormEnctype::UrlEncoded) => {
                let body = plan.urlencoded_body().into_bytes();
                Some(DocumentLoad::post(plan.target, body))
            }
            (FormMethod::Post, enctype) => {
                eprintln!(
                    "render-headless: form submission ignored: enctype {enctype:?} is not supported"
                );
                None
            }
        }
    }

    fn navigate(&mut self, load: &DocumentLoad) -> Result<(), String> {
        if self.options.wpt_audit() {
            // Reftest and harness documents are compared at their own URLs, not after
            // script navigates elsewhere; file navigation is never permitted.
            return Err("WPT audit requested another document navigation".to_owned());
        }
        if self.navigations >= MAX_NAVIGATIONS {
            if !self.navigation_limit_reached {
                eprintln!("render-headless: navigation limit {MAX_NAVIGATIONS} reached");
            }
            self.navigation_limit_reached = true;
            return Ok(());
        }
        if !matches!(load.url.scheme(), "http" | "https" | "file") {
            eprintln!(
                "render-headless: ignoring navigation to unsupported URL scheme {:?}",
                load.url.scheme()
            );
            return Ok(());
        }
        self.early = EarlyResources::default();
        let (document, final_url, early, nested_allowed) =
            load_document(&self.transport, &mut self.network, &mut self.cookies, load)?;
        self.early = early;
        self.navigations = self.navigations.saturating_add(1);
        let mut entry = HistoryEntry::new(final_url.clone());
        entry.document = Some(u64::try_from(self.navigations).expect("bounded navigation count"));
        if load.history == HistoryBehavior::Reload && final_url == load.url {
            entry.state.clone_from(&self.history.current().state);
        }
        if load.history == HistoryBehavior::Push {
            self.history.push(entry)
        } else {
            self.history.replace(entry)
        }
        .map_err(|error| error.to_string())?;
        self.traversals.clear();
        self.reset_document(document, final_url, nested_allowed);
        self.sync_history_position();
        self.page
            .runtime_mut()
            .restore_history_state(self.history.current().state.as_deref())
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Replace the displayed document while keeping the transport, cookie jar,
    /// font backend and the overall audit deadline. Every per-document cache
    /// and lifecycle flag starts over; counters aggregate over the audit.
    fn reset_document(&mut self, document: Document, final_url: Url, nested_allowed: bool) {
        self.fetch_queue = PageFetchQueue::default();
        let page_options = self.page_options;
        self.page = Page::from_document_unrendered(document, page_options, &final_url);
        self.page
            .runtime_mut()
            .set_nested_network_allowed(nested_allowed);
        self.page
            .runtime_mut()
            .set_nested_script_audit(self.options.wpt_harness_report.is_some());
        self.page.runtime_mut().install_viewport(
            self.options.viewport_width as f32,
            self.options.viewport_height as f32,
            0.0,
            0.0,
        );
        self.page
            .runtime_mut()
            .install_device_pixel_ratio(f64::from(self.options.device_scale));
        self.base_url = final_url;
        self.style_sheets = ExternalStyleSheets::default();
        self.attempted_styles.clear();
        self.images = ImageResources::default();
        self.attempted_images.clear();
        self.started_scripts.clear();
        self.script_origins.clear();
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.import_map = ImportMap::default();
        self.font_loader = Arc::new(DocumentFontLoader::new());
        self.attempted_fonts.clear();
        self.transitions = TransitionState::default();
        self.last_render = None;
        render_core::paint::prune_unused_scaled_images();
        self.computed_styles.clear();
        self.last_geometry.clear();
        self.rendered_revision = None;
        self.needs_render = true;
        self.initial_script_scan_done = false;
        self.dom_content_loaded = false;
        self.load_fired = false;
        self.styles_pending = true;
        self.scripts_pending = true;
        self.images_pending = true;
        self.fonts_pending = true;
        self.fired_meta_refresh = None;
        self.document_started_at = Instant::now();
        self.sync_cookies();
        self.refresh_geometry_context();
        self.page
            .runtime_mut()
            .install_geometry_host(Box::new(self.geometry_host.clone()));
    }

    /// The first `<meta http-equiv="refresh">` in tree order, resolved against
    /// the current document URL.
    fn meta_refresh(&self) -> Option<MetaRefresh> {
        let dom = self.page.document().dom();
        let mut stack = vec![dom.document()];
        while let Some(node) = stack.pop() {
            if let Some(NodeKind::Element(element)) =
                dom.node(node).map(render_core::dom::Node::kind)
            {
                let refresh = element.namespace == render_core::dom::Namespace::Html
                    && element.local_name == "meta"
                    && dom
                        .attribute(node, "http-equiv")
                        .ok()
                        .flatten()
                        .is_some_and(|value| value.eq_ignore_ascii_case("refresh"));
                if refresh
                    && let Some(content) = dom.attribute(node, "content").ok().flatten()
                    && let Some((delay, target)) = parse_meta_refresh(content)
                {
                    let url = if target.is_empty() {
                        self.base_url.clone()
                    } else {
                        self.base_url.join(&target).ok()?
                    };
                    return Some(MetaRefresh {
                        node,
                        content: content.to_owned(),
                        url,
                        delay,
                    });
                }
            }
            if let Some(children) = dom.children(node) {
                stack.extend(children.iter().rev().copied());
            }
        }
        None
    }

    fn meta_refresh_request(&mut self) -> Option<DocumentLoad> {
        let refresh = self.meta_refresh()?;
        let key = (refresh.node, refresh.content.clone());
        if self.fired_meta_refresh.as_ref() == Some(&key) {
            return None;
        }
        if self.document_started_at.elapsed() < refresh.delay {
            return None;
        }
        self.fired_meta_refresh = Some(key);
        Some(DocumentLoad::get(refresh.url))
    }

    fn meta_refresh_wait(&self) -> Option<Duration> {
        if self.navigation_limit_reached {
            return None;
        }
        let refresh = self.meta_refresh()?;
        let key = (refresh.node, refresh.content.clone());
        if self.fired_meta_refresh.as_ref() == Some(&key) {
            return None;
        }
        Some(
            refresh
                .delay
                .saturating_sub(self.document_started_at.elapsed()),
        )
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    fn apply_stylesheets(&mut self) -> bool {
        let plan = plan_external_style_sheets(
            self.page.document(),
            &self.base_url,
            DocumentLimits::default(),
        );
        let current: HashSet<ExternalStyleSheetKey> =
            plan.resources.iter().map(|r| r.key.clone()).collect();
        self.attempted_styles.retain(|key| current.contains(key));

        let mut fresh = Vec::new();
        for resource in &plan.resources {
            if !self.attempted_styles.contains(&resource.key) {
                fresh.push(resource.clone());
                self.attempted_styles.insert(resource.key.clone());
            }
        }
        let mut activity = false;
        if !fresh.is_empty() {
            let requests = fresh.iter().map(|r| r.request.clone()).collect();
            let timing = std::env::var_os("RENDER_STAGE_TIMING").is_some();
            let fetch_started = Instant::now();
            let results = self.fetch_resources(requests, |_| ResourceKind::Css);
            let fetch_elapsed = fetch_started.elapsed();
            let apply_started = Instant::now();
            let subset = StylesheetFetchPlan {
                revision: plan.revision,
                resources: fresh,
                diagnostics: Vec::new(),
            };
            let application = apply_stylesheet_batch_prepared(
                self.page.document(),
                &subset,
                results,
                &self.early.prepared,
            );
            if timing {
                eprintln!(
                    "render-headless stylesheet batch fetch={:?} apply={:?} loaded={} failed={}",
                    fetch_elapsed,
                    apply_started.elapsed(),
                    application.loaded.len(),
                    application.failed.len(),
                );
            }
            self.count_stylesheet_diagnostics(&application.diagnostics);
            self.stylesheets_loaded += application.loaded.len();
            for loaded in &application.loaded {
                let _ = self
                    .page
                    .queue_dom_event(PageDomEvent::new(loaded.key.owner, "load"));
            }
            for key in &application.failed {
                let _ = self
                    .page
                    .queue_dom_event(PageDomEvent::new(key.owner, "error"));
            }
            self.merge_stylesheets(&plan, &application.style_sheets);
            self.needs_render = true;
            activity = true;
        } else if current
            .iter()
            .filter(|key| self.style_sheets.get(key).is_some())
            .count()
            != self.style_sheets.len()
        {
            // A removed or retargeted <link> must also leave the external map.
            // Do not invalidate geometry merely because a clean turn re-scanned
            // the same already-loaded sheets.
            self.merge_stylesheets(&plan, &ExternalStyleSheets::default());
        }
        self.styles_pending = false;
        activity
    }

    fn merge_stylesheets(&mut self, plan: &StylesheetFetchPlan, incoming: &ExternalStyleSheets) {
        let mut merged = ExternalStyleSheets::default();
        for resource in &plan.resources {
            if !merged.insert_cloned_from(resource.key.clone(), incoming) {
                let _ = merged.insert_cloned_from(resource.key.clone(), &self.style_sheets);
            }
        }
        self.style_sheets = merged;
        self.refresh_geometry_context();
    }

    fn apply_scripts(&mut self) -> Result<bool, String> {
        let plan = if self.initial_script_scan_done {
            plan_unstarted_classic_scripts(
                self.page.document(),
                &self.base_url,
                ScriptDiscoveryLimits::default(),
                &self.started_scripts,
                true,
            )
        } else {
            self.initial_script_scan_done = true;
            plan_classic_scripts(
                self.page.document(),
                &self.base_url,
                ScriptDiscoveryLimits::default(),
            )
        };
        self.import_map = plan.import_map().clone();
        let owners: Vec<NodeId> = plan.owners().collect();
        if owners.is_empty() && plan.resources.is_empty() {
            self.scripts_pending = false;
            return Ok(false);
        }
        self.started_scripts.extend(owners.iter().copied());
        let timing = std::env::var_os("RENDER_STAGE_TIMING").is_some();
        let started = Instant::now();
        let requests = plan.requests();
        let fetch_started = Instant::now();
        let results = self.fetch_resources(requests, |index| plan.resource_kind(index));
        let fetch_elapsed = fetch_started.elapsed();
        let prepare_started = Instant::now();
        let mut preparation = prepare_script_sources_with_resources(
            self.page.document().dom().revision(),
            &plan,
            results,
            &runtime_limits(),
            &self.early.prepared,
        );
        self.fetch_module_dependencies(&mut preparation)?;
        preparation.finish_modules();
        let prepare_elapsed = prepare_started.elapsed();
        if timing {
            eprintln!(
                "render-headless script batch scripts={} resources={} fetch={:?} fetch_modules_and_compile={:?}",
                preparation.scripts.len(),
                plan.resources.len(),
                fetch_elapsed,
                prepare_elapsed,
            );
        }
        self.count_script_diagnostics(&preparation.diagnostics);
        let origins = sorted_script_origins(&preparation);
        self.scripts_pending = false;
        if preparation.scripts.is_empty() {
            return Ok(!owners.is_empty());
        }
        self.scripts_queued += preparation.scripts.len();
        let queue = self.page.queue_prepared_scripts(
            preparation.revision,
            preparation.scripts.into_iter().map(Into::into).collect(),
        );
        for error in &queue.errors {
            self.script_load_errors = self.script_load_errors.saturating_add(1);
            eprintln!("render-headless: could not queue script: {error}");
        }
        let failed: HashSet<(NodeId, usize)> = queue
            .errors
            .iter()
            .filter_map(|error| match error {
                render_core::page::DocumentScriptQueueError::Queue {
                    owner,
                    source_order,
                    ..
                } => Some((*owner, *source_order)),
                _ => None,
            })
            .collect();
        let task_origins: HashMap<_, _> = queue
            .queued
            .iter()
            .copied()
            .zip(
                origins
                    .into_iter()
                    .filter(|(source_order, owner, _)| !failed.contains(&(*owner, *source_order))),
            )
            .map(|(task, (source_order, owner, final_url))| {
                (task, (owner, source_order, final_url))
            })
            .collect();
        self.script_origins.extend(task_origins);
        self.run_script_batch();
        if timing {
            eprintln!(
                "render-headless script batch total={:?} executed={}",
                started.elapsed(),
                self.scripts_executed
            );
        }
        self.needs_render = true;
        Ok(true)
    }

    fn fetch_module_dependencies(
        &mut self,
        preparation: &mut ScriptBatchPreparation,
    ) -> Result<(), String> {
        loop {
            let pending = preparation.pending_module_requests();
            if pending.is_empty() {
                return Ok(());
            }
            let results = self.fetch_batch(pending.clone());
            preparation.absorb_module_results(&pending, results, &runtime_limits());
        }
    }

    /// Apply script-requested scroll positions (`window.scrollTo`,
    /// `scrollBy`, `scroll` and `scrollIntoView`). The runtime has already
    /// updated its viewport snapshot; the headless surface renders the next
    /// frame at the latest target. The renderer clamps to the document range.
    #[allow(
        clippy::float_cmp,
        reason = "scroll requests assign exact f32 offsets; equality detects a real change"
    )]
    fn apply_scroll_requests(&mut self) -> bool {
        let targets = self.page.runtime_mut().take_pending_element_scroll();
        let mut changed = !targets.is_empty();
        for target in targets {
            let _ = self
                .page
                .queue_dom_event(PageDomEvent::new(target, "scroll"));
        }
        let requests = self.page.runtime_mut().take_pending_scroll_requests();
        for request in requests {
            #[allow(clippy::cast_possible_truncation)]
            let x = request.x.max(0.0) as f32;
            #[allow(clippy::cast_possible_truncation)]
            let y = request.y.max(0.0) as f32;
            if x != self.scroll_x || y != self.scroll_y {
                self.scroll_x = x;
                self.scroll_y = y;
                changed = true;
            }
        }
        if changed {
            self.needs_render = true;
        }
        changed
    }

    // A task can be followed by any number of promise reactions. Consume its
    // origin once, even when the script ran in a later page turn after yielding.
    fn record_script_task(&mut self, job: &PageJob) -> Option<ScriptOrigin> {
        let PageJob::Task { id, .. } = job else {
            return None;
        };
        let origin = self.script_origins.remove(id)?;
        // The legacy scripts_executed field counts external loads. Track all
        // completed prepared script tasks independently for audit evidence.
        self.completed_script_tasks = self.completed_script_tasks.saturating_add(1);
        if origin.2.is_some() {
            self.scripts_executed = self.scripts_executed.saturating_add(1);
            let _ = self
                .page
                .queue_dom_event(PageDomEvent::new(origin.0, "load"));
        }
        Some(origin)
    }

    fn run_script_batch(&mut self) {
        let started = Instant::now();
        for _ in 0..SCRIPT_BATCH_TURN_BUDGET {
            if started.elapsed() >= SCRIPT_BATCH_TIME_BUDGET || self.expired() {
                break;
            }
            let turn_started = Instant::now();
            match self.page.run_one_turn_without_render() {
                Ok(Some(turn)) => {
                    let timing = std::env::var_os("RENDER_STAGE_TIMING").is_some();
                    let execution_count = turn.executions.len();
                    for execution in turn.executions {
                        let origin = self.record_script_task(&execution.job);
                        if timing {
                            let label = origin.as_ref().map_or_else(
                                || format!("{:?}", execution.job),
                                |(_, order, url)| {
                                    url.as_ref().map_or_else(
                                        || format!("inline:{order}"),
                                        |url| format!("{order}:{url}"),
                                    )
                                },
                            );
                            eprintln!(
                                "render-headless script turn elapsed={:?} executions={} source={} result={}",
                                turn_started.elapsed(),
                                execution_count,
                                label,
                                execution.result.is_ok(),
                            );
                        }
                        if let Err(error) = execution.result {
                            self.script_runtime_errors =
                                self.script_runtime_errors.saturating_add(1);
                            eprintln!("render-headless: script failed: {}", error.message());
                        }
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    eprintln!("render-headless: page turn failed: {error}");
                    break;
                }
            }
        }
        self.note_page_change();
    }

    /// Dispatch a snapshot. Only an otherwise idle page may wait, up to its next wake-up.
    /// Requests enqueued by callbacks yield to timers and document events.
    fn service_page_fetches(&mut self, wait: Duration) -> bool {
        if self.expired() {
            return false;
        }
        self.fetch_queue
            .waiting
            .extend(self.page.take_pending_fetch_requests());
        let mut activity = false;
        while self.fetch_queue.active.len() < DEFAULT_PER_ORIGIN_CONCURRENCY {
            let Some(request) = self.fetch_queue.waiting.pop_front() else {
                break;
            };
            let id = request.id;
            let credentials = request.credentials;
            let result = self
                .start_page_fetch(&request)
                .err()
                .map(|error| Err(render_net::FetchError::Transport(error)));
            self.fetch_queue.active.push_back(PageFetch {
                id,
                credentials,
                result,
            });
            activity = true;
        }
        let mut wait = wait.min(self.deadline.saturating_duration_since(Instant::now()));
        while !self.expired() {
            let Some((id, result)) = self.fetch_queue.take_ready(wait) else {
                break;
            };
            if self.expired() {
                break;
            }
            let outcome =
                result
                    .map_err(|error| error.to_string())
                    .and_then(|(policy, response)| {
                        policy.finish(response, |url, field| {
                            let _ = self.cookies.set_cookie(url, field);
                        })
                    });
            self.sync_cookies();
            wait = Duration::ZERO;
            if let Err(error) = self.page.settle_fetch(id, outcome) {
                self.script_runtime_errors = self.script_runtime_errors.saturating_add(1);
                eprintln!(
                    "render-headless: fetch settlement callback failed: {}",
                    error.message()
                );
            }
            self.page_fetches = self.page_fetches.saturating_add(1);
            self.sync_cookies();
            activity = true;
        }
        self.note_page_change();
        activity
    }

    fn start_page_fetch(&self, request: &PendingFetch) -> Result<(), String> {
        let id = request.id;
        let transfer = cors::Transfer::prepare(
            &self.base_url,
            request,
            self.page.runtime().is_pending_video_fetch(request.id),
            |outgoing| self.cookies.decorate_request(outgoing),
        )?;
        let transfer = if self.page.runtime().is_pending_nested_fetch(request.id) {
            transfer.restrict_nested()?
        } else {
            transfer
        };
        let sender = self.fetch_queue.sender.clone();
        let transport = self.transport.clone();
        let cancel = self.fetch_queue.cancel.clone();
        std::thread::Builder::new()
            .name("headless-fetch".to_owned())
            .spawn(move || {
                let result = (|| {
                    if let Some(options) = transfer.preflight {
                        let response = transport.fetch(&options, &cancel)?;
                        if !transfer.policy.permits(&response, &transfer.actual) {
                            return Err(render_net::FetchError::Transport(
                                cors::BLOCKED_MESSAGE.to_owned(),
                            ));
                        }
                    }
                    let response = transport.fetch(&transfer.actual, &cancel)?;
                    Ok((transfer.policy, response))
                })();
                let _ = sender.send((id, result));
            })
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn service_dynamic_imports(&mut self) -> bool {
        let loads = self.page.take_pending_module_loads();
        if loads.is_empty() {
            return false;
        }
        // Register each currently queued exact child graph before starting
        // blocking headless transfers. This keeps simultaneous imports of a
        // failed module one shared in-flight request, just like the desktop.
        let mut fetches = Vec::new();
        for load in loads {
            if !self.page.pending_module_load_allowed(load.id) {
                self.page
                    .reject_dynamic_import(load.id, cors::BLOCKED_MESSAGE);
                self.page.drain_pending_microtasks();
                continue;
            }
            let referrer = Url::parse(&load.referrer).unwrap_or_else(|_| self.base_url.clone());
            // Each document owns its import map; a nested document must not
            // accidentally inherit the embedding page's bare-name mappings.
            // Child import maps are not connected yet, so use URL resolution.
            let map = if load.nested_origin.is_some() {
                ImportMap::default()
            } else {
                self.import_map.clone()
            };
            let target = if load.inline_module.is_some() {
                Ok(referrer.clone())
            } else {
                map.resolve(&referrer, &load.specifier)
            };
            let Ok(target) = target else {
                self.page.reject_dynamic_import(
                    load.id,
                    format!(
                        "import specifier {:?} cannot be resolved from {}",
                        load.specifier, load.referrer
                    ),
                );
                self.page.drain_pending_microtasks();
                continue;
            };
            if load.inline_module.is_none()
                && load.nested_origin.is_some()
                && self.page.reuse_child_module_graph(load.id, target.as_str())
            {
                self.page.drain_pending_microtasks();
                continue;
            }
            fetches.push((load, target, map));
        }
        for (load, target, map) in fetches {
            if !self.page.pending_module_load_allowed(load.id) {
                self.page
                    .reject_dynamic_import(load.id, cors::BLOCKED_MESSAGE);
                self.page.drain_pending_microtasks();
                continue;
            }
            let entry_key = load
                .inline_module
                .as_ref()
                .map_or_else(|| module_key(&target), |inline| inline.key.clone());
            match self.load_module_graph(
                target,
                map,
                load.nested_origin.as_deref(),
                load.inline_module,
            ) {
                Ok(graph) => {
                    let units = graph.entry(&entry_key).map(|entry| {
                        entry
                            .units
                            .into_iter()
                            .map(|unit| DynamicModuleUnit {
                                key: unit.key,
                                compiled: unit.compiled,
                                resolutions: unit.resolutions,
                            })
                            .collect::<Vec<_>>()
                    });
                    match units {
                        Some(units) => {
                            if let Err(error) = self
                                .page
                                .resolve_dynamic_import(load.id, &entry_key, &units)
                            {
                                self.page.reject_dynamic_import_error(load.id, &error);
                            }
                        }
                        None => self.page.reject_dynamic_import(
                            load.id,
                            "the imported module could not be compiled",
                        ),
                    }
                }
                Err(error) => {
                    self.page.reject_dynamic_import_error(load.id, &error);
                }
            }
            self.page.drain_pending_microtasks();
        }
        self.note_page_change();
        true
    }

    fn load_module_graph(
        &mut self,
        root: Url,
        map: ImportMap,
        nested_origin: Option<&str>,
        inline_module: Option<InlineModuleSource>,
    ) -> Result<ModuleGraph, JsError> {
        let mut graph = ModuleGraph::new();
        graph.set_import_map(map);
        graph.reject_unhandled_attributes(nested_origin.is_some());
        let module_request = |url| {
            cors::restrict_nested_module_request(
                FetchRequest::get(url).with_accept(SCRIPT_ACCEPT),
                nested_origin,
            )
        };
        let mut requests = if let Some(inline) = inline_module {
            graph.add_inline_source(&inline.key, root, &inline.source, &runtime_limits());
            graph
                .take_pending()
                .into_iter()
                .map(module_request)
                .collect::<Result<Vec<_>, _>>()
                .map_err(JsError::type_error)?
        } else {
            vec![module_request(root).map_err(JsError::type_error)?]
        };
        loop {
            let results = self.fetch_batch(requests.clone());
            for (request, result) in requests.iter().zip(results) {
                let outcome = match result {
                    Ok(response)
                        if !cors::nested_module_response_permitted(
                            request,
                            &response,
                            nested_origin,
                        ) =>
                    {
                        Err(cors::BLOCKED_MESSAGE.to_owned())
                    }
                    other => module_outcome(other),
                };
                graph.complete(&request.url, outcome, &runtime_limits());
            }
            let pending = graph.take_pending();
            if pending.is_empty() {
                if let Some(failure) = graph.take_failures().into_iter().next() {
                    return Err(failure.error);
                }
                return Ok(graph);
            }
            requests = pending
                .into_iter()
                .map(module_request)
                .collect::<Result<_, _>>()
                .map_err(JsError::type_error)?;
        }
    }

    fn apply_fonts(&mut self, output: &DocumentRenderOutput) -> bool {
        self.fonts_pending = false;
        if !self.font_loader.has_pending_network() {
            return false;
        }
        let families = used_font_families(&output.styles);
        let characters = self
            .font_loader
            .document_characters((1, 1), self.page.document().dom());
        let urls = self
            .font_loader
            .plan_fetches(families.iter().map(String::as_str), &characters);
        let fresh: Vec<Url> = urls
            .into_iter()
            .filter(|url| !self.attempted_fonts.contains(url))
            .collect();
        if fresh.is_empty() {
            return false;
        }
        for url in &fresh {
            self.attempted_fonts.insert(url.clone());
        }
        let plan = FontFetchPlan::new(fresh);
        let results = self.fetch_batch(plan.requests());
        let batch = apply_font_batch(&plan, results);
        for failure in &batch.failures {
            self.font_failures = self.font_failures.saturating_add(1);
            eprintln!(
                "render-headless: webfont {} failed: {}",
                failure.url, failure.message
            );
        }
        self.fonts_loaded += batch.resources.len();
        self.font_loader.install_fetched(&batch.resources);
        self.needs_render = true;
        !batch.resources.is_empty() || !batch.failures.is_empty()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one batch tracks planning, per-element load state, decode results and error events in order"
    )]
    fn apply_images(&mut self, output: Option<&DocumentRenderOutput>, final_pass: bool) -> bool {
        self.images_pending = false;
        let context = ImageSelectionContext {
            viewport_width: self.options.viewport_width.max(1),
            viewport_height: self.options.viewport_height.max(1),
            device_pixel_ratio_milli: (self.options.device_scale.max(0.001) * 1_000.0).round()
                as u32,
        };
        let styles = output.map_or(&self.computed_styles, |output| &output.styles);
        let plan = plan_images_with_styles_and_context(
            self.page.document(),
            styles,
            &self.base_url,
            &self.images,
            ImageLimits::default(),
            context,
        );
        self.attempted_images
            .retain(|key| plan.resources.iter().any(|resource| &resource.key == key));
        let fresh: Vec<_> = plan
            .resources
            .iter()
            .filter(|resource| !self.attempted_images.contains(&resource.key))
            .cloned()
            .collect();
        let viewport = LazyImageViewport {
            geometry: &self.last_geometry,
            x: self.scroll_x,
            y: self.scroll_y,
            width: context.viewport_width as f32,
            height: context.viewport_height as f32,
        };
        let accepted = (self.rendered_revision
            == Some(self.page.document().dom().revision().as_u64()))
        .then_some(&viewport);
        let fresh = admit_image_batch(
            fresh,
            self.page.document().dom(),
            styles,
            accepted,
            self.load_fired || final_pass,
        )
        .resources;
        if fresh.is_empty() {
            return false;
        }
        for resource in &fresh {
            self.attempted_images.insert(resource.key.clone());
            if resource.key.source == ImageSource::Element {
                self.page.document_mut().dom_mut().set_image_state(
                    resource.key.owner,
                    render_core::dom::ImageLoadState::Pending,
                );
                self.page.remove_canvas_image(resource.key.owner);
            }
        }
        let requests = fresh
            .iter()
            .map(|resource| resource.request.clone())
            .collect();
        let results = self.fetch_resources(requests, |_| ResourceKind::Image);
        let subset = ImageFetchPlan {
            revision: plan.revision,
            document_url: plan.document_url.clone(),
            resources: fresh,
            diagnostics: Vec::new(),
        };
        let application = apply_image_batch_prepared(
            self.page.document(),
            &subset,
            results,
            &mut self.images,
            ImageLimits::default(),
            &self.early.prepared,
        );
        self.images_loaded += application.loaded.len();
        for loaded in &application.loaded {
            if loaded.source == ImageSource::Element {
                self.page.document_mut().dom_mut().set_image_state(
                    loaded.owner,
                    render_core::dom::ImageLoadState::Loaded {
                        width: loaded.width,
                        height: loaded.height,
                    },
                );
                if let Some(image) = self.images.get_for_node(loaded.owner) {
                    self.page
                        .install_canvas_image_shared(loaded.owner, Arc::clone(&image.image));
                }
            }
            if matches!(
                loaded.source,
                ImageSource::Element | ImageSource::VideoPoster
            ) {
                let _ = self
                    .page
                    .queue_dom_event(PageDomEvent::new(loaded.owner, "load"));
            }
        }
        let element_owners: Vec<NodeId> = subset
            .resources
            .iter()
            .filter(|resource| resource.key.source == ImageSource::Element)
            .map(|resource| resource.key.owner)
            .collect();
        for diagnostic in &application.diagnostics {
            if diagnostic.severity != crate::images::ImageDiagnosticSeverity::Error
                || diagnostic.code == ImageResourceDiagnosticCode::StaleSource
            {
                continue;
            }
            self.image_errors = self.image_errors.saturating_add(1);
            let Some(owner) = diagnostic.owner else {
                continue;
            };
            if !element_owners.contains(&owner) {
                continue;
            }
            self.page
                .document_mut()
                .dom_mut()
                .set_image_state(owner, render_core::dom::ImageLoadState::Broken);
            self.page.remove_canvas_image(owner);
            let _ = self.page.queue_dom_event(PageDomEvent::new(owner, "error"));
        }
        self.needs_render = true;
        !subset.resources.is_empty()
    }

    fn advance_ready_state(&mut self) -> bool {
        let state = self.page.runtime().document_ready_state();
        if state == DocumentReadyState::Loading {
            if !self.initial_script_scan_done
                || self.styles_pending
                || self.scripts_pending
                || self.page.has_pending_immediate_work()
                || !self.page.pending_module_load_queue_empty()
            {
                return false;
            }
            self.page
                .runtime_mut()
                .set_document_ready_state(DocumentReadyState::Interactive);
            let target = self.page.document().dom().document();
            let _ = self
                .page
                .queue_dom_event(PageDomEvent::new(target, "DOMContentLoaded").bubbles(true));
            self.dom_content_loaded = true;
            return true;
        }
        if state == DocumentReadyState::Interactive && !self.load_fired {
            if !self.dom_content_loaded
                || self.styles_pending
                || self.scripts_pending
                || self.images_pending
                || self.fonts_pending
                || self.page.prepare_connected_frames()
                || self.page.has_pending_immediate_work()
                || !self.page.pending_module_load_queue_empty()
            {
                return false;
            }
            self.page
                .runtime_mut()
                .set_document_ready_state(DocumentReadyState::Complete);
            let target = self.page.document().dom().document();
            let _ = self.page.queue_dom_event(PageDomEvent::new(target, "load"));
            self.load_fired = true;
            return true;
        }
        false
    }

    fn refresh_geometry_context(&mut self) {
        let (_, canvas_images) = self.page.publish_render_resources();
        let mut images = self.images.clone();
        if let Err(error) = images.overlay(&canvas_images, ImageLimits::default()) {
            eprintln!("render-headless could not publish geometry canvas pixels: {error}");
        }
        self.geometry_host.update(crate::geometry::GeometryContext {
            quirks_mode: self.page.document().quirks_mode(),
            base_url: self.base_url.clone(),
            styles: self.style_sheets.clone(),
            images,
            interaction: InteractionState::default(),
            transitions: self.transitions.clone(),
            options: self.page_options.render,
            document_started: self.document_started_at,
            font_loader: Arc::clone(&self.font_loader),
        });
        self.page.runtime_mut().invalidate_element_geometry();
    }

    fn publish_accepted_scroll(&mut self, accepted: render_core::layout::PhysicalPoint) {
        // A style/layout change can shrink the root scrolling area without a
        // new script request. The raster has already clamped its viewport;
        // publish that same accepted origin instead of retaining stale state.
        let previous = self.last_render.as_ref().map_or(
            render_core::layout::PhysicalPoint { x: 0.0, y: 0.0 },
            |previous| previous.paint_viewport_origin,
        );
        if self.scroll_x.to_bits() != accepted.x.to_bits()
            || self.scroll_y.to_bits() != accepted.y.to_bits()
        {
            self.scroll_x = accepted.x;
            self.scroll_y = accepted.y;
            self.page.runtime_mut().install_viewport(
                self.options.viewport_width as f32,
                self.options.viewport_height as f32,
                self.scroll_x,
                self.scroll_y,
            );
        }
        // CSSOM View §13.2: viewport scrolling fires a bubbling scroll
        // event at Document. Compare accepted (clamped) render offsets, not
        // requests that may have been coalesced or clamped to no change.
        if previous.x.to_bits() != accepted.x.to_bits()
            || previous.y.to_bits() != accepted.y.to_bits()
        {
            let document = self.page.document().dom().document();
            let _ = self
                .page
                .queue_dom_event(PageDomEvent::new(document, "scroll").bubbles(true));
        }
    }

    fn render(&mut self) -> Result<(), String> {
        let (_, canvas_images) = self.page.publish_render_resources();
        let mut render_images = self.images.clone();
        render_images
            .overlay(&canvas_images, ImageLimits::default())
            .map_err(|error| format!("could not publish canvas pixels: {error}"))?;
        let frame_documents = self.page.runtime().frame_documents();
        let diagnostic_replay = std::env::var_os("RENDER_DEBUG_COMPOSITOR").is_some()
            || std::env::var_os("RENDER_DEBUG_COMPOSITOR_FINAL").is_some()
            || std::env::var_os("RENDER_DEBUG_FINAL_RASTER").is_some();
        let options = DocumentRenderOptions {
            layout: LayoutOptions {
                viewport: PhysicalSize {
                    width: self.options.viewport_width as f32,
                    height: self.options.viewport_height as f32,
                },
                ..LayoutOptions::default()
            },
            scroll_offset: render_core::layout::PhysicalPoint {
                x: self.scroll_x,
                y: self.scroll_y,
            },
            device_scale: self.options.device_scale,
            animation_time: self.document_started_at.elapsed().as_secs_f32(),
            retain_paint_images: diagnostic_replay,
            ..DocumentRenderOptions::default()
        };
        self.font_loader.begin_document((1, 1));
        let installer = SystemFontFaceInstaller {
            backend: &self.fonts,
            loader: &self.font_loader,
        };
        let mut output = {
            let backends = DocumentBackends {
                text_measurer: self.fonts.as_ref(),
                text_shaper: self.fonts.as_ref(),
                glyph_masks: self.fonts.as_ref(),
                font_face_installer: Some(&installer),
            };
            self.page.document().render_with_nested_scroll(
                options,
                backends,
                &self.base_url,
                &self.style_sheets,
                &render_images,
                &InteractionState::default(),
                &mut self.transitions,
                &frame_documents,
                self.page.runtime().element_scroll_offsets(),
            )
        };
        if diagnostic_replay && output.augmented_paint_images.is_none() {
            // The augmented table includes any generated SVG and iframe
            // surfaces. Otherwise keep the exact input table, including
            // canvas/media overlays, from the render that produced the list.
            output.augmented_paint_images = Some(render_images);
        }
        if std::env::var_os("RENDER_DEBUG_COMPOSITOR_FINAL").is_none() {
            let images = output
                .augmented_paint_images
                .as_ref()
                .unwrap_or(&self.images);
            self.debug_compositor_report(&options, &output.display.list, images);
        }
        let revision = output.revision.as_u64();
        let metrics = render_core::document::element_metrics_from_layout(&output.layout.fragments);
        let geometry = metrics
            .iter()
            .map(|(&node, metrics)| (node, metrics.border))
            .collect();
        self.refresh_geometry_context();
        let projection = render_core::document::viewport_geometry_projection(
            self.page.document().dom(),
            &output.formatting,
            &output.styles,
            &output.layout.fragments,
        );
        let _ = self
            .page
            .publish_render_metrics_with_projection(revision, metrics, projection);
        let _ = self.page.publish_computed_styles(revision, &output.styles);
        self.publish_accepted_scroll(output.paint_viewport_origin);
        self.page.queue_pending_runtime_microtasks();
        self.computed_styles = output.styles.clone();
        self.last_geometry = geometry;
        self.rendered_revision = Some(revision);
        self.last_render = Some(output);
        self.needs_render = false;
        Ok(())
    }

    fn debug_final_replay(
        &self,
        output: &render_core::document::DocumentRenderOutput,
        timed_out: bool,
    ) {
        // Keep diagnostic paint work outside the navigation elapsed time and
        // run only against the final settled display list. This avoids timing
        // partially loaded layer trees or delaying resource discovery by
        // repeated 32-frame scroll probes.
        if !timed_out
            && (std::env::var_os("RENDER_DEBUG_COMPOSITOR_FINAL").is_some()
                || std::env::var_os("RENDER_DEBUG_FINAL_RASTER").is_some())
        {
            let options = DocumentRenderOptions {
                device_scale: self.options.device_scale,
                ..DocumentRenderOptions::default()
            };
            let images = output
                .augmented_paint_images
                .as_ref()
                .unwrap_or(&self.images);
            if std::env::var_os("RENDER_DEBUG_COMPOSITOR_FINAL").is_some() {
                self.debug_compositor_report(&options, &output.display.list, images);
            }
            if std::env::var_os("RENDER_DEBUG_FINAL_RASTER").is_some() {
                self.debug_final_raster_scroll(&options, output, images);
            }
        }
    }

    /// Reports whether the scene can use the incremental scroll compositor.
    ///
    /// A headless run has no window, so the retained path is not used for
    /// output; this exists so `RENDER_DEBUG_COMPOSITOR=1` can explain a live
    /// site's scroll fallback without opening one.
    fn debug_compositor_report(
        &self,
        options: &DocumentRenderOptions,
        display: &render_core::paint::DisplayList,
        images: &ImageResources,
    ) {
        if std::env::var_os("RENDER_DEBUG_COMPOSITOR").is_none() {
            return;
        }
        let scaled = if (options.device_scale - 1.0).abs() > f32::EPSILON {
            display.clone().scaled(options.device_scale)
        } else {
            display.clone()
        };
        match CompositorCache::from_display_list(
            Arc::new(scaled.clone()),
            options.raster_background,
        ) {
            Some(cache) => {
                eprintln!(
                    "render-headless compositor retained layers={}",
                    cache.layer_count()
                );
                if std::env::var_os("RENDER_DEBUG_COMPOSITOR_SCROLL").is_some() {
                    self.debug_compositor_scroll(&cache, options, images);
                }
                if std::env::var_os("RENDER_DEBUG_COMPOSITOR_COMPARE").is_some() {
                    self.debug_compositor_compare(&cache, options, &scaled, images);
                }
            }
            None => eprintln!(
                "render-headless compositor fallback: the scene uses a command the retained path cannot replay"
            ),
        }
    }

    fn debug_compositor_scroll(
        &self,
        cache: &CompositorCache,
        options: &DocumentRenderOptions,
        images: &ImageResources,
    ) {
        let mut samples = Vec::new();
        for step in 0..32 {
            let origin = render_core::layout::PhysicalPoint {
                x: 0.0,
                y: f32::from(u16::try_from(step).unwrap_or(0)) * 16.0 * options.device_scale,
            };
            let started = std::time::Instant::now();
            let _ = cache.render(origin, self.fonts.as_ref(), Some(images), None);
            samples.push(started.elapsed().as_micros());
        }
        let cold = samples[0];
        samples.sort_unstable();
        let median = samples[samples.len() / 2];
        eprintln!(
            "render-headless compositor scroll16 median_us={median} p95_us={} max_us={}",
            samples[samples.len() * 95 / 100],
            samples[samples.len() - 1],
        );
        let stats = cache.stats();
        eprintln!(
            "render-headless compositor cache cold_us={cold} frames={} bands_rasterized={} cached_bands={} cached_bytes={} evicted_bands={}",
            stats.frames,
            stats.bands_rasterized,
            stats.cached_bands,
            stats.cached_bytes,
            stats.evicted_bands,
        );
    }

    fn debug_final_raster_scroll(
        &self,
        options: &DocumentRenderOptions,
        output: &render_core::document::DocumentRenderOutput,
        images: &ImageResources,
    ) {
        use render_core::paint::{CpuRasterizer, NoRasterCancellation, PaintScene, RasterRequest};
        let scene = PaintScene::from_display_list(output.display.list.scaled(options.device_scale));
        let initial = render_core::layout::PhysicalPoint {
            x: output.paint_viewport_origin.x * options.device_scale,
            y: output.paint_viewport_origin.y * options.device_scale,
        };
        let mut times = Vec::with_capacity(16);
        let mut diagnostic_count = 0_usize;
        let mut first_exact = false;
        for step in 0_u16..16 {
            let origin = render_core::layout::PhysicalPoint {
                x: initial.x,
                y: initial.y + f32::from(step) * 16.0 * options.device_scale,
            };
            let start = Instant::now();
            let frame = CpuRasterizer
                .rasterize_request(
                    RasterRequest::new(&scene, options.raster_background, self.fonts.as_ref())
                        .with_images(images)
                        .with_viewport_origin(origin),
                    &NoRasterCancellation,
                )
                .expect("diagnostic raster is not cancelled");
            times.push(start.elapsed().as_micros());
            diagnostic_count += frame.diagnostics.len();
            if step == 0 {
                first_exact = frame.surface == output.raster.surface;
            }
        }
        let cold = times[0];
        times.sort_unstable();
        eprintln!(
            "render-headless final raster scroll16 median_us={} p95_us={} max_us={} first_us={cold} first_exact={first_exact} diagnostics={diagnostic_count}",
            times[times.len() / 2],
            times[times.len() * 95 / 100],
            times[times.len() - 1],
        );
    }

    fn debug_compositor_compare(
        &self,
        cache: &CompositorCache,
        options: &DocumentRenderOptions,
        scaled: &render_core::paint::DisplayList,
        images: &ImageResources,
    ) {
        let scene = render_core::paint::PaintScene::from_display_list(scaled.clone());
        for step in [0.0_f32, 200.0, 600.0] {
            let origin = render_core::layout::PhysicalPoint {
                x: 0.0,
                y: step * options.device_scale,
            };
            let composited_started = std::time::Instant::now();
            let composited = cache.render(origin, self.fonts.as_ref(), Some(images), None);
            let composited_micros = composited_started.elapsed().as_micros();
            let full = render_core::paint::CpuRasterizer
                .rasterize_request(
                    render_core::paint::RasterRequest::new(
                        &scene,
                        options.raster_background,
                        self.fonts.as_ref(),
                    )
                    .with_images(images)
                    .with_viewport_origin(origin),
                    &render_core::paint::NoRasterCancellation,
                )
                .expect("the debug comparison is not cancelled");
            let width = composited.surface.width() as usize;
            let mut mismatched = 0_usize;
            let mut bounds: Option<(u32, u32, u32, u32)> = None;
            let mut samples = Vec::new();
            let mut max_delta = 0_u8;
            for (index, (left, right)) in composited
                .surface
                .pixels()
                .iter()
                .zip(full.surface.pixels())
                .enumerate()
            {
                let delta = [left.red, left.green, left.blue, left.alpha]
                    .into_iter()
                    .zip([right.red, right.green, right.blue, right.alpha])
                    .map(|(left, right)| left.abs_diff(right))
                    .max()
                    .unwrap_or(0);
                max_delta = max_delta.max(delta);
                if delta <= 1 {
                    continue;
                }
                mismatched += 1;
                let x = u32::try_from(index % width).unwrap_or(0);
                let y = u32::try_from(index / width).unwrap_or(0);
                bounds = Some(match bounds {
                    Some((left, top, right, bottom)) => {
                        (left.min(x), top.min(y), right.max(x), bottom.max(y))
                    }
                    None => (x, y, x, y),
                });
                if samples.len() < 3 {
                    samples.push((x, y, *left, *right));
                }
            }
            eprintln!(
                "render-headless compositor scroll={step} mismatched_pixels={mismatched} max_channel_delta={max_delta} composited_us={composited_micros} bounds={bounds:?} samples={samples:?}"
            );
            if let Ok(directory) = std::env::var("RENDER_DEBUG_COMPOSITOR_DUMP") {
                let base = std::path::Path::new(&directory);
                let _ = std::fs::create_dir_all(base);
                let _ = write_surface_png(
                    &composited.surface,
                    &base.join(format!("composited-{step}.png")),
                );
                let _ = write_surface_png(&full.surface, &base.join(format!("full-{step}.png")));
            }
        }
    }

    fn run_page_turns(&mut self, budget: usize) -> bool {
        let mut activity = false;
        let now = self.document_started_at.elapsed();
        if let Err(error) = self.page.advance_time_to(now) {
            eprintln!("render-headless: could not advance the page clock: {error}");
        }
        for _ in 0..budget {
            if self.expired() {
                break;
            }
            match self.page.run_one_turn_without_render() {
                Ok(Some(turn)) => {
                    activity = true;
                    for execution in turn.executions {
                        self.record_script_task(&execution.job);
                        if let Err(error) = execution.result {
                            self.script_runtime_errors =
                                self.script_runtime_errors.saturating_add(1);
                            eprintln!("render-headless: script task failed: {}", error.message());
                        }
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    eprintln!("render-headless: page turn failed: {error}");
                    break;
                }
            }
        }
        if self.page.publish_canvas_changes() {
            activity = true;
        }
        self.page.drain_pending_microtasks();
        if self.note_page_change() {
            activity = true;
        }
        activity
    }

    /// Marks a render dirty when the DOM moved past the last committed frame.
    fn note_page_change(&mut self) -> bool {
        let revision = self.page.document().dom().revision().as_u64();
        if self
            .rendered_revision
            .is_some_and(|rendered| rendered != revision)
        {
            self.needs_render = true;
            return true;
        }
        false
    }

    fn fetch_resources(
        &mut self,
        requests: Vec<FetchRequest>,
        kind: impl Fn(usize) -> ResourceKind,
    ) -> Vec<FetchResult> {
        let Some(network) = &self.network else {
            return self.fetch_batch(requests);
        };
        let deadline = self
            .deadline
            .min(Instant::now() + Duration::from_secs(30))
            .max(Instant::now() + Duration::from_millis(250));
        let accept = requests.first().and_then(|r| r.accept.clone());
        let mut pending = Vec::new();
        let mut ordinary = Vec::new();
        let mut results = vec![None; requests.len()];
        for (index, request) in requests.into_iter().enumerate() {
            let request = self.cookies.decorate_request(request);
            if let Some(handle) = self.early.claim(&request) {
                pending.push((index, handle));
            } else if kind(index) != ResourceKind::Image && index < 32 {
                let observer = self.early.prepared.observer(kind(index), runtime_limits());
                pending.push((index, network.submit_observed(request, observer)));
            } else {
                ordinary.push((index, request));
            }
        }
        if let Some(accept) = accept {
            self.early.discard(&accept);
        }
        if !ordinary.is_empty() {
            let (indices, requests): (Vec<_>, Vec<_>) = ordinary.into_iter().unzip();
            let fetched = self.transport.fetch_batch(
                requests,
                &BatchOptions {
                    timeout: deadline.saturating_duration_since(Instant::now()),
                    ..BatchOptions::default()
                },
                &CancelToken::default(),
            );
            for (index, result) in indices.into_iter().zip(fetched) {
                results[index] = Some(result);
            }
        }
        for (index, handle) in pending {
            results[index] = Some(
                handle
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|_| {
                        handle.cancel();
                        Err(render_net::FetchError::Timeout)
                    }),
            );
        }
        let results = results
            .into_iter()
            .map(|r| r.unwrap_or(Err(render_net::FetchError::WorkerStopped)))
            .collect::<Vec<_>>();
        for response in results.iter().flatten() {
            let _ = self.cookies.absorb_response(response);
        }
        results
    }

    fn fetch_batch(&mut self, requests: Vec<FetchRequest>) -> Vec<FetchResult> {
        if requests.is_empty() {
            return Vec::new();
        }
        let requests = requests
            .into_iter()
            .map(|request| self.cookies.decorate_request(request))
            .collect();
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        let timeout = remaining
            .max(Duration::from_millis(250))
            .min(Duration::from_secs(30));
        let results = self.transport.fetch_batch(
            requests,
            &BatchOptions {
                timeout,
                ..BatchOptions::default()
            },
            &CancelToken::default(),
        );
        for response in results.iter().flatten() {
            let _ = self.cookies.absorb_response(response);
        }
        results
    }

    fn count_stylesheet_diagnostics(&mut self, diagnostics: &[StylesheetResourceDiagnostic]) {
        for diagnostic in diagnostics {
            match diagnostic.severity {
                crate::resources::StylesheetDiagnosticSeverity::Error => {
                    self.css_errors = self.css_errors.saturating_add(1);
                }
                crate::resources::StylesheetDiagnosticSeverity::Warning => {
                    self.css_warnings = self.css_warnings.saturating_add(1);
                }
            }
        }
    }

    fn count_script_diagnostics(&mut self, diagnostics: &[ScriptResourceDiagnostic]) {
        for diagnostic in diagnostics {
            if diagnostic.severity != ScriptResourceSeverity::Error {
                continue;
            }
            self.script_load_errors = self.script_load_errors.saturating_add(1);
            if let Some(owner) = diagnostic.owner {
                let _ = self.page.queue_dom_event(PageDomEvent::new(owner, "error"));
            }
        }
    }

    fn health(
        &self,
        output: &DocumentRenderOutput,
        elapsed: Duration,
        timed_out: bool,
    ) -> HeadlessHealth {
        let dom = self.page.document().dom();
        let mut elements = 0usize;
        let mut stack = vec![dom.document()];
        while let Some(node) = stack.pop() {
            if matches!(
                dom.node(node).map(render_core::dom::Node::kind),
                Some(NodeKind::Element(_))
            ) {
                elements = elements.saturating_add(1);
            }
            if let Some(children) = dom.children(node) {
                stack.extend(children.iter().copied());
            }
        }
        HeadlessHealth {
            url: self.options.url.clone(),
            final_url: self.base_url.clone(),
            ready_state: self
                .page
                .runtime()
                .document_ready_state()
                .as_str()
                .to_owned(),
            viewport_width: self.options.viewport_width,
            viewport_height: self.options.viewport_height,
            device_scale: self.options.device_scale,
            surface_width: output.raster.surface.width(),
            surface_height: output.raster.surface.height(),
            dom_elements: elements,
            boxes: self.last_geometry.len(),
            display_items: output.display.list.items().len(),
            stylesheets_loaded: self.stylesheets_loaded,
            css_errors: self.css_errors,
            css_warnings: self.css_warnings,
            scripts_queued: self.scripts_queued,
            scripts_executed: self.scripts_executed,
            scripts_failed: self.script_load_errors,
            scripts_threw: self.script_runtime_errors,
            images_loaded: self.images_loaded,
            images_failed: self.image_errors,
            fonts_loaded: self.fonts_loaded,
            font_failures: self.font_failures,
            page_fetches: self.page_fetches,
            navigations: self.navigations,
            elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            timed_out,
        }
    }

    fn geometry_json(
        &self,
        output: &render_core::document::DocumentRenderOutput,
    ) -> Vec<HeadlessGeometry> {
        const MAX_GEOMETRY_ENTRIES: usize = 2_000;
        let dom = self.page.document().dom();
        // Use precisely the projection installed in CSSOM View. Raw layout
        // coordinates are intentionally still the default health format, but
        // are not equivalent to getBoundingClientRect on a transformed,
        // fixed, sticky or scrolled element.
        let origin = output.paint_viewport_origin;
        let viewport = ElementRect {
            x: origin.x,
            y: origin.y,
            width: self.options.viewport_width as f32,
            height: self.options.viewport_height as f32,
        };
        let projected = self.options.client_geometry.then(|| {
            render_core::document::viewport_geometry_projection(
                dom,
                &output.formatting,
                &output.styles,
                &output.layout.fragments,
            )
            .map(|projection| {
                projection
                    .project_with_scroll(viewport, self.page.runtime().element_scroll_offsets())
            })
            .unwrap_or_default()
        });
        self.last_geometry
            .iter()
            .take(MAX_GEOMETRY_ENTRIES)
            .filter_map(|(node, raw)| {
                let mut rect = *raw;
                if let Some(projected) = &projected {
                    rect = projected.get(node).map_or(
                        ElementRect {
                            x: raw.x - origin.x,
                            y: raw.y - origin.y,
                            ..*raw
                        },
                        |metrics| metrics.border,
                    );
                }
                let node_id = NodeId::from_u64(*node);
                let candidate = dom.node(node_id)?;
                let NodeKind::Element(element) = candidate.kind() else {
                    return None;
                };
                Some(HeadlessGeometry {
                    node: *node,
                    tag: element.local_name.clone(),
                    id: dom
                        .attribute(node_id, "id")
                        .ok()
                        .flatten()
                        .map(str::to_owned),
                    class: dom
                        .attribute(node_id, "class")
                        .ok()
                        .flatten()
                        .map(str::to_owned),
                    dom_path: self
                        .options
                        .client_geometry
                        .then(|| element_ordinal_path(dom, node_id))
                        .flatten(),
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                })
            })
            .collect()
    }
}

/// The browser oracle can construct this same path using element.children.
/// Keep this optional: unlike class/id matching, it distinguishes repeated
/// list items and does not require changing the test document.
fn element_ordinal_path(dom: &render_core::dom::Dom, node: NodeId) -> Option<Vec<usize>> {
    let mut path = Vec::new();
    let mut current = node;
    while let Some(parent) = dom.parent(current) {
        let ordinal = dom
            .children(parent)?
            .iter()
            .filter(|&&child| {
                dom.node(child)
                    .is_some_and(|n| matches!(n.kind(), NodeKind::Element(_)))
            })
            .position(|&child| child == current)?;
        path.push(ordinal);
        current = parent;
    }
    if current != dom.document() {
        return None;
    }
    path.reverse();
    Some(path)
}

type ScriptOrigin = (NodeId, usize, Option<Url>);

fn sorted_script_origins(
    preparation: &ScriptBatchPreparation,
) -> Vec<(usize, NodeId, Option<Url>)> {
    use render_core::script::ScriptScheduling;
    let mut origins = preparation
        .scripts
        .iter()
        .enumerate()
        .map(|(input_order, script)| {
            (
                script.scheduling,
                script.source_order,
                input_order,
                script.owner,
                script.final_url.clone(),
            )
        })
        .collect::<Vec<_>>();
    origins.sort_by_key(
        |(scheduling, source_order, input_order, _, _)| match scheduling {
            ScriptScheduling::ParserBlocking => (0, *source_order),
            ScriptScheduling::Async => (1, *input_order),
            ScriptScheduling::Defer => (2, *source_order),
        },
    );
    origins
        .into_iter()
        .map(|(_, source_order, _, owner, final_url)| (source_order, owner, final_url))
        .collect()
}

fn used_font_families(styles: &BTreeMap<NodeId, ComputedStyle>) -> Vec<String> {
    styles
        .values()
        .filter_map(|style| {
            style
                .get("font-family")
                .map(|value| value.css_text().to_owned())
        })
        .collect()
}

fn build_transport(proxy: Option<&str>) -> Result<HttpTransport, String> {
    match proxy {
        None => Ok(HttpTransport::new(FetchConfig::default())),
        Some(value) if value.eq_ignore_ascii_case("direct") => {
            Ok(HttpTransport::with_http_proxy(FetchConfig::default(), None))
        }
        Some(value) => {
            let proxy = HttpProxyConfig::parse(value)
                .map_err(|error| format!("invalid --proxy value: {error}"))?;
            Ok(HttpTransport::with_http_proxy(
                FetchConfig::default(),
                Some(proxy),
            ))
        }
    }
}

/// One document load, whether it is the first navigation or a same-tab
/// navigation requested later by page script or a meta refresh.
#[derive(Clone, Debug)]
struct DocumentLoad {
    url: Url,
    method: HttpMethod,
    body: Option<Vec<u8>>,
    history: HistoryBehavior,
}

impl DocumentLoad {
    fn get(url: Url) -> Self {
        Self {
            url,
            method: HttpMethod::Get,
            body: None,
            history: HistoryBehavior::Push,
        }
    }

    fn post(url: Url, body: Vec<u8>) -> Self {
        Self {
            url,
            method: HttpMethod::Post,
            body: Some(body),
            history: HistoryBehavior::Push,
        }
    }
}

/// A due-or-upcoming `<meta http-equiv="refresh">` navigation.
#[derive(Clone, Debug)]
struct MetaRefresh {
    node: NodeId,
    content: String,
    url: Url,
    delay: Duration,
}

fn load_document(
    transport: &HttpTransport,
    network: &mut Option<NetworkWorker>,
    cookies: &mut CookieJar,
    load: &DocumentLoad,
) -> Result<(Document, Url, EarlyResources, bool), String> {
    let url = &load.url;
    match url.scheme() {
        "http" | "https" => {
            let mut request = FetchRequest::new(load.method, url.clone())
                .for_document_navigation()
                .with_accept("text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.1");
            if let Some(body) = &load.body {
                request = request
                    .with_header("Content-Type", "application/x-www-form-urlencoded")
                    .with_body(body.clone());
            }
            let request = cookies.decorate_request(request);
            if network.is_none() {
                *network = NetworkWorker::start_with_config(
                    transport.clone(),
                    render_net::NetworkWorkerConfig {
                        worker_count: DEFAULT_PER_ORIGIN_CONCURRENCY,
                        ..render_net::NetworkWorkerConfig::default()
                    },
                )
                .ok();
            }
            let stream = network
                .as_ref()
                .filter(|_| load.method == HttpMethod::Get)
                .map(|worker| {
                    NavigationStream::new(
                        url.clone(),
                        worker.clone(),
                        cookies.clone(),
                        None,
                        runtime_limits(),
                    )
                });
            let observed = stream.as_ref().map(|s| transport.observed(s.clone()));
            let response = observed
                .as_ref()
                .unwrap_or(transport)
                .fetch(&request, &CancelToken::default())
                .map_err(|error| format!("navigation to {url} failed: {error}"))?;
            let _ = cookies.absorb_response(&response);
            let nested_allowed = cors::allows_nested_network(&response);
            if response.body.len() > MAX_PAGE_BYTES {
                return Err(format!(
                    "navigation body is {} bytes; limit is {MAX_PAGE_BYTES}",
                    response.body.len()
                ));
            }
            let media_type = response
                .content_type
                .as_ref()
                .map(|content_type| content_type.media_type.as_str());
            if !matches!(media_type, None | Some("text/html" | "text/plain")) {
                return Err(format!(
                    "response content type {:?} is not renderable as a document",
                    media_type.unwrap_or_default()
                ));
            }
            if !response.status.is_success() && response.body.is_empty() {
                return Err(format!(
                    "server returned HTTP status {} with an empty body",
                    response.status.as_u16()
                ));
            }
            if let Some(stream) = stream {
                // EOF observation only seals the speculative parser now.
                // Our synchronous navigation caller already owns the final
                // response, outside the transport, so complete canonical
                // parsing before claiming its DOM and early resource handles.
                // Otherwise successfully fetched eager resources are dropped
                // and the fallback document would fetch them a second time.
                stream.finalize_response(&response);
                if let (Some(document), early) = stream.finish() {
                    return Ok((document, response.final_url, early, nested_allowed));
                }
            }
            let decode = if media_type == Some("text/plain") {
                decode_html_bytes
            } else {
                decode_html_document_bytes
            };
            let decoded = decode(
                &response.body,
                &HtmlDecodeOptions {
                    transport_encoding_label: response
                        .content_type
                        .as_ref()
                        .and_then(|content_type| content_type.charset.clone()),
                    ..HtmlDecodeOptions::default()
                },
            )
            .map_err(|error| format!("HTML decoding failed: {error}"))?;
            let html = if media_type == Some("text/plain") {
                format!(
                    "<!doctype html><html><head><title>Plain text</title></head><body><pre>{}</pre></body></html>",
                    escape_html(&decoded.text)
                )
            } else {
                decoded.text
            };
            Ok((
                Document::parse(&html),
                response.final_url,
                EarlyResources::default(),
                nested_allowed,
            ))
        }
        "file" => {
            let path = url
                .to_file_path()
                .map_err(|()| format!("file URL has no local path: {url}"))?;
            let bytes = fs::read(&path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?;
            if bytes.len() > MAX_PAGE_BYTES {
                return Err(format!(
                    "document is {} bytes; limit is {MAX_PAGE_BYTES}",
                    bytes.len()
                ));
            }
            let decoded = decode_html_document_bytes(&bytes, &HtmlDecodeOptions::default())
                .map_err(|error| format!("HTML decoding failed: {error}"))?;
            Ok((
                Document::parse(&decoded.text),
                url.clone(),
                EarlyResources::default(),
                false,
            ))
        }
        scheme => Err(format!(
            "unsupported URL scheme {scheme:?}; use http, https or file"
        )),
    }
}

/// Whether a form's target names the context already displayed. A blank or
/// `_self`/`_top`/`_parent` target stays here; `_blank` is the only target
/// this single-context runner refuses to follow.
fn form_submission_is_same_tab(
    dom: &render_core::dom::Dom,
    form: NodeId,
    submitter: Option<NodeId>,
) -> bool {
    let target = submitter
        .and_then(|node| dom.attribute(node, "formtarget").ok().flatten())
        .or_else(|| dom.attribute(form, "target").ok().flatten())
        .unwrap_or_default();
    !target.eq_ignore_ascii_case("_blank")
}

/// Parse the `content` of `<meta http-equiv="refresh">` into (delay, URL text).
/// The URL is empty for a plain timed reload. Invalid directives are ignored.
fn parse_meta_refresh(content: &str) -> Option<(Duration, String)> {
    let content = content.trim_start();
    let (seconds, rest) = content
        .split_once(';')
        .map_or((content, None), |(seconds, rest)| (seconds, Some(rest)));
    let seconds: f64 = seconds.trim().parse().ok()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    // Meta refresh delays beyond a day belong to a recording, not an audit.
    let delay = Duration::from_secs_f64(seconds.min(86_400.0));
    let Some(rest) = rest else {
        return Some((delay, String::new()));
    };
    let rest = rest.trim_start();
    if rest.is_empty() {
        return Some((delay, String::new()));
    }
    let (keyword, value) = rest.split_once('=')?;
    if !keyword.trim().eq_ignore_ascii_case("url") {
        return None;
    }
    let value = value.trim();
    let value = value
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
        .or_else(|| {
            value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
        })
        .unwrap_or(value);
    Some((delay, value.trim().to_owned()))
}

fn module_outcome(result: FetchResult) -> Result<(Url, String), String> {
    match result {
        Ok(response) if !response.status.is_success() => Err(format!(
            "module server returned HTTP status {}",
            response.status.as_u16()
        )),
        Ok(response) => Ok((
            response.final_url,
            String::from_utf8_lossy(&response.body).into_owned(),
        )),
        Err(error) => Err(error.to_string()),
    }
}

fn runtime_limits() -> render_core::js::RuntimeLimits {
    let mut limits = render_core::js::RuntimeLimits::default();
    if let Ok(value) = std::env::var("RENDER_JS_STEPS")
        && let Ok(steps) = value.parse::<usize>()
    {
        limits.max_execution_steps = steps;
    }
    limits
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn json_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character < ' ' => {
                use std::fmt::Write as _;
                let _ = write!(escaped, "\\u{:04x}", character as u32);
            }
            character => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}
