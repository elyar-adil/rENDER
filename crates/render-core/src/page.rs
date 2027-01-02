//! A single-page coordinator joining script execution and rendering revisions.
//!
//! [`Page`] owns one parsed [`Document`], one JavaScript realm, one event loop,
//! and one rendering invalidation cursor. Script tasks always mutate that same
//! DOM arena. A completed event-loop turn derives a phase plan from the DOM
//! mutation journal, renders only when the plan requires work, and diffs the
//! resulting display list against the preceding snapshot.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::time::{Duration, Instant};

use render_css::computed::ComputedStyle;
use url::Url;

use crate::document::{Document, DocumentBackends, DocumentRenderOptions, DocumentRenderOutput};
use crate::dom::{Dom, DomRevision, Namespace, Node, NodeId, NodeKind};
use crate::event_loop::{
    ClockError, EventLoop, EventLoopLimits, MicrotaskCheckpoint, MicrotaskId, QueueError, Runnable,
    TaskId, TaskSource, TimerId, TurnOutcome,
};
use crate::image::{DecodedImage, ImageLimits, ImageResources};
use crate::interaction::{FocusNavigationDirection, FocusTransition, sequential_focus_target};
use crate::invalidation::{InvalidationCursor, InvalidationError, RenderingInvalidationPlan};
use crate::js::{
    CompiledScript, DynamicModuleUnit, ElementMetrics, ElementRect, FetchOutcome, JsError,
    JsMicrotask, JsRuntime, JsValue, PendingFetch, PendingModuleLoad, RuntimeLimits, ScriptOutcome,
    TimerRequest,
};
use crate::layout::SimpleTextMeasurer;
use crate::module_graph::{ModuleEntry, ModuleGraph, module_key};
use crate::paint::{DisplayListDiff, NoGlyphMasks, ReferenceTextShaper};
use crate::script::{
    ClassicScript, ScriptDiagnostic, ScriptDiscoveryLimits, ScriptScheduling, ScriptSource,
    discover_scripts,
};

/// Page-level memory bounds in addition to per-script and scheduler limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageLimits {
    /// Total UTF-8 bytes retained by queued script tasks and microtasks.
    pub max_queued_script_bytes: usize,
}

impl Default for PageLimits {
    fn default() -> Self {
        Self {
            max_queued_script_bytes: 16 * 1_024 * 1_024,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PageOptions {
    pub page_limits: PageLimits,
    pub runtime_limits: RuntimeLimits,
    pub event_loop_limits: EventLoopLimits,
    pub render: DocumentRenderOptions,
}

/// Opaque work carried by the page event loop.
///
/// The enum is the typed extension point for future promise jobs, event
/// dispatch, parser callbacks, and networking completion tasks. Unsupported
/// work is not represented as a stringly typed callback.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum PageTask {
    Script(String),
    CompiledScript(CompiledScript),
    /// A parser-created classic script: its element is the write insertion
    /// point and `document.currentScript` while it runs (HTML §8.4.3).
    ParserScript(String, NodeId),
    /// [`PageTask::ParserScript`] for a script the embedding already compiled.
    CompiledParserScript(CompiledScript, NodeId),
    /// Declare and evaluate a module and the modules it imports.
    Module(ModuleEntry),
    /// A completed transfer. Its promise, XHR or media callbacks run at the
    /// networking task's normal checkpoint, including any host time slices.
    FetchResponse {
        id: u64,
        outcome: Result<FetchOutcome, String>,
    },
    JsMicrotask(JsMicrotask),
    /// Fire one registered script timer (timeout, interval, or animation
    /// frame callback). Ids are the runtime's timer identities.
    Timer {
        id: u64,
    },
    /// Dispatch a trusted DOM event as if produced by the user agent.
    DispatchEvent(PageDomEvent),
}

/// A trusted DOM event queued by the embedding on behalf of real input.
#[derive(Clone, Debug, PartialEq)]
pub struct PageDomEvent {
    pub target: NodeId,
    pub event_type: String,
    pub bubbles: bool,
    pub cancelable: bool,
    /// Whether the event crosses a shadow root (DOM §2.9 `composed`). The UI
    /// events a user agent generates from input are composed by their own
    /// specifications, and everything else is not.
    pub composed: bool,
    /// Extra event properties beyond the standard Event fields, such as
    /// `key` on keyboard events.
    pub properties: Vec<(String, JsValue)>,
}

impl PageDomEvent {
    #[must_use]
    pub fn new(target: NodeId, event_type: &str) -> Self {
        Self {
            target,
            event_type: event_type.to_owned(),
            bubbles: false,
            cancelable: false,
            composed: false,
            properties: Vec::new(),
        }
    }

    #[must_use]
    pub const fn bubbles(mut self, bubbles: bool) -> Self {
        self.bubbles = bubbles;
        self
    }

    #[must_use]
    pub const fn cancelable(mut self, cancelable: bool) -> Self {
        self.cancelable = cancelable;
        self
    }

    #[must_use]
    pub const fn composed(mut self, composed: bool) -> Self {
        self.composed = composed;
        self
    }

    /// A bubbling `transitionend`/`transitioncancel` for `event`.
    #[must_use]
    pub fn from_transition(event: &crate::css::transition::TransitionEvent) -> Self {
        let event_type = match event.kind {
            crate::css::transition::TransitionEventKind::Run => "transitionrun",
            crate::css::transition::TransitionEventKind::Start => "transitionstart",
            crate::css::transition::TransitionEventKind::End => "transitionend",
            crate::css::transition::TransitionEventKind::Cancel => "transitioncancel",
        };
        let mut dom_event = Self::new(event.node, event_type).bubbles(true);
        dom_event.properties.push((
            "propertyName".to_owned(),
            JsValue::String(event.property.clone().into()),
        ));
        dom_event.properties.push((
            "elapsedTime".to_owned(),
            JsValue::Number(f64::from(event.elapsed_time)),
        ));
        dom_event.properties.push((
            "pseudoElement".to_owned(),
            JsValue::String(String::new().into()),
        ));
        dom_event
    }
}

impl PageTask {
    #[must_use]
    pub fn script(source: impl Into<String>) -> Self {
        Self::Script(source.into())
    }

    fn source_bytes(&self) -> usize {
        match self {
            Self::Script(source) | Self::ParserScript(source, _) => source.len(),
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageQueueError {
    ScriptSourceLimit {
        bytes: usize,
        limit: usize,
    },
    QueuedSourceBytesLimit {
        current: usize,
        additional: usize,
        limit: usize,
    },
    Scheduler(QueueError),
}

impl fmt::Display for PageQueueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScriptSourceLimit { bytes, limit } => {
                write!(
                    formatter,
                    "script source uses {bytes} bytes; limit is {limit}"
                )
            }
            Self::QueuedSourceBytesLimit {
                current,
                additional,
                limit,
            } => write!(
                formatter,
                "queued scripts use {current} bytes and cannot retain {additional} more; limit is {limit}"
            ),
            Self::Scheduler(error) => error.fmt(formatter),
        }
    }
}

impl Error for PageQueueError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Scheduler(error) => Some(error),
            Self::ScriptSourceLimit { .. } | Self::QueuedSourceBytesLimit { .. } => None,
        }
    }
}

impl From<QueueError> for PageQueueError {
    fn from(error: QueueError) -> Self {
        Self::Scheduler(error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentScriptQueueError {
    StaleDiscovery {
        discovered_revision: DomRevision,
        current_revision: DomRevision,
    },
    ExternalScriptPending {
        owner: crate::dom::NodeId,
        source_order: usize,
        resolved_url: Url,
    },
    Queue {
        owner: crate::dom::NodeId,
        source_order: usize,
        error: PageQueueError,
    },
    /// A module script that cannot be linked without the browser resource
    /// loader, or that does not compile.
    Module {
        owner: crate::dom::NodeId,
        source_order: usize,
        message: String,
    },
}

impl fmt::Display for DocumentScriptQueueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleDiscovery {
                discovered_revision,
                current_revision,
            } => write!(
                formatter,
                "script discovery at DOM revision {discovered_revision:?} is stale; current revision is {current_revision:?}"
            ),
            Self::ExternalScriptPending { resolved_url, .. } => write!(
                formatter,
                "external script {resolved_url} requires the browser resource loader"
            ),
            Self::Queue { error, .. } => error.fmt(formatter),
            Self::Module { message, .. } => formatter.write_str(message),
        }
    }
}

impl Error for DocumentScriptQueueError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Queue { error, .. } => Some(error),
            Self::StaleDiscovery { .. }
            | Self::ExternalScriptPending { .. }
            | Self::Module { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentScriptQueue {
    pub revision: DomRevision,
    pub queued: Vec<TaskId>,
    pub diagnostics: Vec<ScriptDiagnostic>,
    pub errors: Vec<DocumentScriptQueueError>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreparedPageScript {
    pub owner: crate::dom::NodeId,
    pub source_order: usize,
    pub scheduling: ScriptScheduling,
    pub compiled: CompiledScript,
    /// Set for `type="module"` scripts: the linked graph to evaluate instead
    /// of running `compiled` as a classic script.
    pub module: Option<ModuleEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageJob {
    Task {
        id: TaskId,
        source: TaskSource,
    },
    Microtask {
        id: MicrotaskId,
    },
    /// A user-agent `slotchange` event fired after slot assignment changed.
    SlotChange {
        slot: NodeId,
    },
}

/// A script result remains observable even when execution throws after making
/// earlier DOM changes. Such partial mutations still participate in rendering.
#[derive(Clone, Debug, PartialEq)]
pub struct PageExecution {
    pub job: PageJob,
    pub result: Result<ScriptOutcome, JsError>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageRenderUpdate {
    pub previous_revision: Option<DomRevision>,
    pub revision: DomRevision,
    pub display_list_diff: Option<DisplayListDiff>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageTurnOutcome {
    pub event_loop: TurnOutcome,
    pub executions: Vec<PageExecution>,
    pub invalidation: RenderingInvalidationPlan,
    pub render: Option<PageRenderUpdate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageError {
    Invalidation(InvalidationError),
    /// The embedding requested a clock instant earlier than the page's
    /// current virtual time.
    Clock(ClockError),
}

impl fmt::Display for PageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalidation(error) => error.fmt(formatter),
            Self::Clock(error) => error.fmt(formatter),
        }
    }
}

impl Error for PageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Invalidation(error) => Some(error),
            Self::Clock(error) => Some(error),
        }
    }
}

impl From<InvalidationError> for PageError {
    fn from(error: InvalidationError) -> Self {
        Self::Invalidation(error)
    }
}

impl From<ClockError> for PageError {
    fn from(error: ClockError) -> Self {
        Self::Clock(error)
    }
}

/// Summary of one [`Page::pump_until_idle`] call.
#[derive(Clone, Debug)]
pub struct PagePumpOutcome {
    pub executed_turns: usize,
    pub rendered_turns: usize,
    /// Per-task script results observed during the pump, keyed by task id.
    /// Embeddings use these to honor `preventDefault()` on trusted events.
    pub task_results: Vec<(TaskId, Result<ScriptOutcome, JsError>)>,
}

/// Upper bound of turns per pump so a runaway `setInterval` cannot starve the
/// embedding; remaining work stays queued for the next pump.
pub const MAX_PUMP_TURNS: usize = 1024;

/// Coordinator for one document and its persistent JavaScript realm.
pub struct Page {
    document: Document,
    runtime: JsRuntime,
    event_loop: EventLoop<PageTask>,
    // Report task results and publish invalidation only after the entire
    // checkpoint. This includes the watched event's native default action.
    suspended_executions: Vec<PageExecution>,
    invalidation: InvalidationCursor,
    snapshot: Option<DocumentRenderOutput>,
    render_options: DocumentRenderOptions,
    limits: PageLimits,
    max_script_source_bytes: usize,
    queued_source_bytes: usize,
    task_source_bytes: BTreeMap<TaskId, usize>,
    microtask_source_bytes: BTreeMap<MicrotaskId, usize>,
    /// Runtime timer id -> event-loop timer id for timers awaiting their
    /// deadline. Entries are removed when they fire or are cancelled.
    js_timers: BTreeMap<u64, TimerId>,
    /// Latest border-box geometry per DOM node, refreshed after each render.
    geometry_index: BTreeMap<u64, ElementRect>,
    /// The iframe documents the latest snapshot painted. Loading or replacing
    /// a frame changes this map without mutating the DOM, so a turn compares
    /// it with the runtime's current map to request a render.
    rendered_frame_documents: BTreeMap<NodeId, (NodeId, Url)>,
    /// Decoded video frames currently presented by `<video>` elements, keyed
    /// by element node. Advanced every pump/turn from the script runtime's
    /// presentation clocks; layout and paint consume them through the
    /// ordinary image resource seams.
    video_frames: ImageResources,
    /// The frame store changed since the last completed raster, so a turn
    /// with no DOM invalidation must still repaint.
    video_frames_dirty: bool,
    /// The 2D canvas engine the script runtime draws into. Its element bitmaps
    /// are published into the image store the paint path reads.
    canvas: crate::canvas::CanvasHandle,
    /// Last `document.title` value this page applied to the document, so a
    /// repeated own-property read is not mistaken for a fresh assignment.
    script_title_override: Option<String>,
    /// Whether the self-hosted Web Animations core reported a running animation
    /// at the last tick.
    web_animations_active: bool,
    /// The slot assignment observed after the last turn. DOM §4.2.2.5 has no
    /// stored list to observe, so a turn compares this snapshot with the
    /// current tree and fires `slotchange` for every slot that changed.
    slot_assignments: Vec<(NodeId, Vec<NodeId>)>,
}

impl Page {
    /// Parse and render an initial snapshot with deterministic reference
    /// backends.
    #[must_use]
    pub fn new(html: &str) -> Self {
        Self::with_options(html, PageOptions::default())
    }

    /// Create a page whose JavaScript realm observes the committed document URL.
    #[must_use]
    pub fn with_url(html: &str, document_url: &Url) -> Self {
        Self::with_options_and_url(html, PageOptions::default(), document_url)
    }

    /// Create a URL-aware page without synchronously producing its first
    /// layout or paint snapshot.
    ///
    /// Native embeddings can hand the immutable document to a background
    /// renderer and later publish geometry through
    /// [`Self::publish_render_geometry`]. The DOM, JavaScript realm, and
    /// event loop remain owned by this single-threaded page.
    #[must_use]
    pub fn with_url_unrendered(html: &str, document_url: &Url) -> Self {
        Self::with_options_and_url_unrendered(html, PageOptions::default(), document_url)
    }

    /// Parse and render an initial snapshot with deterministic reference
    /// backends and explicit resource options.
    #[must_use]
    ///
    /// # Panics
    ///
    /// The built-in `about:blank` URL is a constant and always parses.
    pub fn with_options(html: &str, options: PageOptions) -> Self {
        Self::with_options_and_url(
            html,
            options,
            &Url::parse("about:blank").expect("about:blank is a valid URL"),
        )
    }

    /// Create a URL-aware page with explicit resource options.
    #[must_use]
    pub fn with_options_and_url(html: &str, options: PageOptions, document_url: &Url) -> Self {
        Self::with_backends_and_url(
            html,
            options,
            DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &NoGlyphMasks,
                font_face_installer: None,
            },
            document_url,
        )
    }

    /// Create a page without an initial render using explicit resource
    /// options. This is the non-blocking counterpart to
    /// [`Self::with_options_and_url`].
    #[must_use]
    pub fn with_options_and_url_unrendered(
        html: &str,
        options: PageOptions,
        document_url: &Url,
    ) -> Self {
        Self::from_document_unrendered(Document::parse(html), options, document_url)
    }

    /// Install a completed parse in a new realm, preserving its node identities.
    #[must_use]
    pub fn from_document_unrendered(
        document: Document,
        options: PageOptions,
        document_url: &Url,
    ) -> Self {
        let mut runtime =
            JsRuntime::with_limits_and_url(document.dom(), options.runtime_limits, document_url);
        let canvas = crate::canvas::CanvasHandle::default();
        runtime.install_canvas_host(Box::new(canvas.clone()));
        let event_loop = EventLoop::with_limits(document.dom(), options.event_loop_limits);
        let invalidation = InvalidationCursor::at_current(document.dom());
        let slot_assignments = document.dom().slot_assignment_snapshot();
        Self {
            document,
            runtime,
            canvas,
            event_loop,
            suspended_executions: Vec::new(),
            invalidation,
            snapshot: None,
            render_options: options.render,
            limits: options.page_limits,
            max_script_source_bytes: options.runtime_limits.max_source_bytes,
            queued_source_bytes: 0,
            task_source_bytes: BTreeMap::new(),
            microtask_source_bytes: BTreeMap::new(),
            js_timers: BTreeMap::new(),
            geometry_index: BTreeMap::new(),
            rendered_frame_documents: BTreeMap::new(),
            video_frames: ImageResources::default(),
            video_frames_dirty: false,
            script_title_override: None,
            web_animations_active: false,
            slot_assignments,
        }
    }

    /// Parse exactly once and create the initial render snapshot.
    #[must_use]
    ///
    /// # Panics
    ///
    /// The built-in `about:blank` URL is a constant and always parses.
    pub fn with_backends(html: &str, options: PageOptions, backends: DocumentBackends<'_>) -> Self {
        Self::with_backends_and_url(
            html,
            options,
            backends,
            &Url::parse("about:blank").expect("about:blank is a valid URL"),
        )
    }

    /// Parse once and bind an explicit committed URL into the initial Realm.
    #[must_use]
    pub fn with_backends_and_url(
        html: &str,
        options: PageOptions,
        backends: DocumentBackends<'_>,
        document_url: &Url,
    ) -> Self {
        let document = Document::parse(html);
        let snapshot = document.render(options.render, backends);
        let mut runtime =
            JsRuntime::with_limits_and_url(document.dom(), options.runtime_limits, document_url);
        let canvas = crate::canvas::CanvasHandle::default();
        runtime.install_canvas_host(Box::new(canvas.clone()));
        let event_loop = EventLoop::with_limits(document.dom(), options.event_loop_limits);
        let invalidation = InvalidationCursor::at_current(document.dom());
        let slot_assignments = document.dom().slot_assignment_snapshot();
        let mut page = Self {
            document,
            canvas,
            runtime,
            event_loop,
            suspended_executions: Vec::new(),
            invalidation,
            snapshot: Some(snapshot),
            render_options: options.render,
            limits: options.page_limits,
            max_script_source_bytes: options.runtime_limits.max_source_bytes,
            queued_source_bytes: 0,
            task_source_bytes: BTreeMap::new(),
            microtask_source_bytes: BTreeMap::new(),
            js_timers: BTreeMap::new(),
            geometry_index: BTreeMap::new(),
            rendered_frame_documents: BTreeMap::new(),
            video_frames: ImageResources::default(),
            video_frames_dirty: false,
            script_title_override: None,
            web_animations_active: false,
            slot_assignments,
        };
        page.refresh_geometry_index();
        page
    }

    #[must_use]
    pub const fn document(&self) -> &Document {
        &self.document
    }

    #[must_use]
    pub const fn document_mut(&mut self) -> &mut Document {
        &mut self.document
    }

    #[must_use]
    pub const fn runtime(&self) -> &JsRuntime {
        &self.runtime
    }

    #[must_use]
    pub const fn runtime_mut(&mut self) -> &mut JsRuntime {
        &mut self.runtime
    }

    /// Scroll the painted element chain first, returning only the unconsumed wheel delta.
    #[must_use]
    pub fn scroll_element_wheel(&mut self, target: NodeId, delta_y: f32) -> f32 {
        self.runtime
            .scroll_element_wheel(self.document.dom(), target, delta_y)
    }

    /// Installs decoded pixels for an image element, so `drawImage` can use
    /// the element as a source (HTML §4.12.5.1.15).
    ///
    /// The embedding owns fetching and decoding; the script runtime never sees
    /// image data. The matching [`render_dom::Dom`] load state is what script
    /// reads as `complete`/`naturalWidth`, so the embedder updates both.
    pub fn install_canvas_image(&mut self, node: NodeId, image: &DecodedImage) {
        self.canvas.install_image(node, image);
    }

    /// Install the same immutable decoded resource the renderer already
    /// owns, without materializing a second canvas bitmap.
    pub fn install_canvas_image_shared(
        &mut self,
        node: NodeId,
        image: std::sync::Arc<DecodedImage>,
    ) {
        self.canvas.install_shared_image(node, image);
    }

    /// Drops the pixels installed for an image element.
    pub fn remove_canvas_image(&mut self, node: NodeId) {
        self.canvas.remove_image(node);
    }

    /// Applies a session-history traversal between entries of this document:
    /// the location moves, `history.state` is restored and `popstate` fires.
    ///
    /// # Errors
    ///
    /// Returns the typed error of a handler that throws, or of a state text
    /// that is not JSON.
    pub fn traverse_same_document(
        &mut self,
        url: &Url,
        state: Option<&str>,
    ) -> Result<bool, JsError> {
        let result = self
            .runtime
            .traverse_history(self.document.dom_mut(), url, state);
        // Traversal runs outside a queued page task. Include promise callbacks
        // and timers scheduled by popstate listeners in the next event loop turn.
        self.drain_runtime_microtasks();
        self.schedule_runtime_timers();
        // A handler's `document.title` assignment reaches the DOM at the end of
        // a turn; this dispatch is not a turn, so it syncs the title itself.
        self.sync_script_title();
        result
    }

    /// The document's title: the text content of its first HTML `title`
    /// element in tree order.
    ///
    /// Returns `None` when the document has no title element or its text is
    /// empty or whitespace-only, so embeddings can fall back to the URL.
    #[must_use]
    pub fn document_title(&self) -> Option<String> {
        let dom = self.document.dom();
        let title = first_html_element_named(dom, dom.document(), "title")?;
        let mut text = String::new();
        collect_text_content(dom, title, &mut text);
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }

    /// Set the document's title, per the `document.title` setter: replace the
    /// text of the existing `title` element, or create one inside `head`
    /// (creating `head` first when the document element exists).
    pub fn set_document_title(&mut self, title: &str) {
        let dom = self.document.dom_mut();
        if let Some(existing) = first_html_element_named(dom, dom.document(), "title") {
            for child in dom.children(existing).unwrap_or_default().to_vec() {
                let _removed = dom.remove_child(existing, child);
            }
            if !title.is_empty() {
                let _appended = dom.append_text(existing, title);
            }
            return;
        }
        let Some(html) = first_html_element_named(dom, dom.document(), "html") else {
            return;
        };
        let head = if let Some(head) = first_html_element_named(dom, html, "head") {
            head
        } else {
            let head = dom.create_element("head");
            let reference = dom
                .children(html)
                .and_then(|children| children.first())
                .copied();
            if dom.insert_before(html, head, reference).is_err() {
                return;
            }
            head
        };
        let title_element = dom.create_element("title");
        if dom.append_child(head, title_element).is_err() {
            return;
        }
        if !title.is_empty() {
            let _appended = dom.append_text(title_element, title);
        }
    }

    /// Apply a script `document.title` assignment to the document.
    ///
    /// The runtime records the assignment as a plain own property on the
    /// document wrapper; this syncs it into the DOM so the embedding observes
    /// title changes through the document like any other source.
    fn sync_script_title(&mut self) {
        let document_object = self.runtime.realm().document_object();
        let Some(value) = self
            .runtime
            .realm()
            .object(document_object)
            .and_then(|object| object.own_property("title"))
            .map(|descriptor| descriptor.value.clone())
        else {
            self.script_title_override = None;
            return;
        };
        let title = match value {
            JsValue::String(text) => text.to_lossy(),
            JsValue::Null | JsValue::Undefined => String::new(),
            other => other.to_js_string().to_lossy(),
        };
        if self.script_title_override.as_deref() == Some(title.as_str()) {
            return;
        }
        self.set_document_title(&title);
        self.script_title_override = Some(title);
    }

    #[must_use]
    pub const fn event_loop(&self) -> &EventLoop<PageTask> {
        &self.event_loop
    }

    /// A host time slice ended between callbacks of one logical turn. Pump
    /// again before delivering external callbacks or publishing a new frame.
    #[must_use]
    pub const fn has_suspended_checkpoint(&self) -> bool {
        self.event_loop.has_suspended_checkpoint()
    }

    #[must_use]
    /// Returns the most recently completed synchronous render snapshot.
    ///
    /// # Panics
    ///
    /// Panics when called on a page created through an unrendered constructor
    /// before a synchronous render has installed a snapshot.
    pub fn snapshot(&self) -> &DocumentRenderOutput {
        self.snapshot
            .as_ref()
            .expect("an unrendered Page has no synchronous snapshot")
    }

    /// Install layout geometry computed by an external renderer when and only
    /// when it still describes this page's current DOM revision.
    ///
    /// This keeps an embedding's render-worker artifacts from making stale
    /// geometry visible to scripts after a navigation or DOM mutation.
    pub fn publish_render_geometry(
        &mut self,
        revision: u64,
        geometry: BTreeMap<u64, ElementRect>,
    ) -> bool {
        if self.document.dom().revision().as_u64() != revision {
            return false;
        }
        self.geometry_index = geometry.clone();
        self.runtime.install_element_geometry(geometry);
        self.queue_pending_runtime_microtasks();
        true
    }

    /// Install the actual used border, padding and scroll metrics computed by
    /// a committed layout, with the same revision gate as legacy border boxes.
    pub fn publish_render_metrics(
        &mut self,
        revision: u64,
        metrics: BTreeMap<u64, ElementMetrics>,
    ) -> bool {
        self.publish_render_metrics_with_projection(revision, metrics, None)
    }

    /// Publish document metrics and the matching viewport projection atomically.
    pub fn publish_render_metrics_with_projection(
        &mut self,
        revision: u64,
        metrics: BTreeMap<u64, ElementMetrics>,
        projection: Option<std::sync::Arc<dyn render_js::ViewportGeometryProjection>>,
    ) -> bool {
        if self.document.dom().revision().as_u64() != revision {
            return false;
        }
        self.geometry_index = metrics
            .iter()
            .map(|(&node, metrics)| (node, metrics.border))
            .collect();
        self.runtime.install_element_metrics_with_projection(
            self.document.dom().revision(),
            metrics,
            projection,
        );
        self.queue_pending_runtime_microtasks();
        true
    }

    /// Install computed styles produced by an external renderer when their DOM
    /// revision is still current. Returns whether the snapshot was installed.
    ///
    /// This is the computed-style counterpart of
    /// [`Self::publish_render_geometry`]: an embedding that renders documents
    /// on a worker publishes both artifacts through these seams, and script
    /// reading `getComputedStyle` sees the same values the frame painted.
    pub fn publish_computed_styles(
        &mut self,
        revision: u64,
        styles: &BTreeMap<NodeId, ComputedStyle>,
    ) -> bool {
        if self.document.dom().revision().as_u64() != revision {
            return false;
        }
        self.runtime
            .install_computed_styles(self.document.dom().revision(), styles);
        true
    }

    fn refresh_runtime_job_roots(&mut self) {
        let include_media = self.runtime.uses_media_source_tasks();
        self.runtime.set_external_microtask_roots(
            self.event_loop
                .microtask_payloads()
                .chain(
                    self.event_loop
                        .ready_task_payloads()
                        .take(if include_media { usize::MAX } else { 0 }),
                )
                .filter_map(|payload| {
                    if let PageTask::JsMicrotask(job) = payload {
                        Some(job)
                    } else {
                        None
                    }
                }),
        );
    }

    /// Transfer platform callbacks produced outside a script task (for
    /// example, intersection changes after layout or scrolling) into the
    /// page event loop's next microtask checkpoint.
    pub fn queue_pending_runtime_microtasks(&mut self) -> usize {
        let mut jobs = self.runtime.take_pending_microtasks().into_iter();
        let mut queued = 0;
        while let Some(job) = jobs.next() {
            if job.is_media_source_task() {
                if self
                    .queue_task(TaskSource::MediaElement, PageTask::JsMicrotask(job.clone()))
                    .is_err()
                {
                    self.runtime
                        .restore_pending_jobs(std::iter::once(job).chain(jobs).collect());
                    break;
                }
            } else if self.queue_microtask(PageTask::JsMicrotask(job)).is_err() {
                self.runtime
                    .restore_pending_jobs(jobs.filter(JsMicrotask::is_media_source_task).collect());
                break;
            }
            queued += 1;
        }
        self.refresh_runtime_job_roots();
        queued
    }

    #[must_use]
    pub const fn queued_script_source_bytes(&self) -> usize {
        self.queued_source_bytes
    }

    /// Queue a script on the DOM-manipulation task source.
    ///
    /// # Errors
    ///
    /// Returns a typed source-byte or scheduler resource-limit error.
    pub fn queue_script(&mut self, source: impl Into<String>) -> Result<TaskId, PageQueueError> {
        self.queue_task(TaskSource::DomManipulation, PageTask::script(source))
    }

    /// Queue an already tokenized and parsed classic script without repeating
    /// compilation in the event-loop task.
    ///
    /// `owner` is the script's `<script>` element for a parser-created script:
    /// it is the insertion point a `document.write` inside the script uses. An
    /// ad-hoc script has none.
    ///
    /// # Errors
    ///
    /// Returns a typed scheduler resource-limit error.
    pub fn queue_compiled_script(
        &mut self,
        script: CompiledScript,
        owner: Option<NodeId>,
    ) -> Result<TaskId, PageQueueError> {
        let task = match owner {
            Some(owner) => PageTask::CompiledParserScript(script, owner),
            None => PageTask::CompiledScript(script),
        };
        self.queue_task(TaskSource::DomManipulation, task)
    }

    /// Queue a revision-bound batch prepared by an embedding resource loader.
    ///
    /// Parser-blocking scripts retain document order. Async scripts then run in
    /// the order the embedding supplies them, which lets a streaming loader
    /// pass completion order. Deferred scripts run last in document order.
    #[must_use]
    pub fn queue_prepared_scripts(
        &mut self,
        revision: DomRevision,
        scripts: Vec<PreparedPageScript>,
    ) -> DocumentScriptQueue {
        let current_revision = self.document.dom().revision();
        if revision != current_revision {
            return DocumentScriptQueue {
                revision,
                queued: Vec::new(),
                diagnostics: Vec::new(),
                errors: vec![DocumentScriptQueueError::StaleDiscovery {
                    discovered_revision: revision,
                    current_revision,
                }],
            };
        }

        let mut parser_blocking = Vec::new();
        let mut deferred = Vec::new();
        let mut asynchronous = Vec::new();
        for script in scripts {
            match script.scheduling {
                ScriptScheduling::ParserBlocking => parser_blocking.push(script),
                ScriptScheduling::Defer => deferred.push(script),
                ScriptScheduling::Async => asynchronous.push(script),
            }
        }
        parser_blocking.sort_by_key(|script| script.source_order);
        deferred.sort_by_key(|script| script.source_order);

        let mut queued = Vec::new();
        let mut errors = Vec::new();
        for script in parser_blocking
            .into_iter()
            .chain(asynchronous)
            .chain(deferred)
        {
            let queued_task = match script.module {
                Some(entry) => {
                    self.queue_task(TaskSource::DomManipulation, PageTask::Module(entry))
                }
                None => self.queue_compiled_script(script.compiled, Some(script.owner)),
            };
            match queued_task {
                Ok(id) => queued.push(id),
                Err(error) => errors.push(DocumentScriptQueueError::Queue {
                    owner: script.owner,
                    source_order: script.source_order,
                    error,
                }),
            }
        }
        DocumentScriptQueue {
            revision,
            queued,
            diagnostics: Vec::new(),
            errors,
        }
    }

    /// Discover document scripts once and queue supported inline scripts in
    /// browser scheduling order.
    ///
    /// External scripts are deliberately reported rather than fetched here:
    /// network I/O belongs to the browser resource coordinator. Module scripts
    /// use deferred scheduling, as required by their script type.
    #[must_use]
    pub fn queue_document_scripts(
        &mut self,
        base_url: &Url,
        limits: ScriptDiscoveryLimits,
    ) -> DocumentScriptQueue {
        let discovery = discover_scripts(&self.document, base_url, limits);
        let current_revision = self.document.dom().revision();
        if discovery.revision != current_revision {
            return DocumentScriptQueue {
                revision: discovery.revision,
                queued: Vec::new(),
                diagnostics: discovery.diagnostics,
                errors: vec![DocumentScriptQueueError::StaleDiscovery {
                    discovered_revision: discovery.revision,
                    current_revision,
                }],
            };
        }

        let external_errors = discovery
            .scripts
            .iter()
            .filter_map(|script| match &script.source {
                ScriptSource::External { resolved_url, .. } => {
                    Some(DocumentScriptQueueError::ExternalScriptPending {
                        owner: script.owner,
                        source_order: script.source_order,
                        resolved_url: resolved_url.clone(),
                    })
                }
                ScriptSource::Inline { .. } => None,
            })
            .collect::<Vec<_>>();
        if !external_errors.is_empty() {
            return DocumentScriptQueue {
                revision: discovery.revision,
                queued: Vec::new(),
                diagnostics: discovery.diagnostics,
                errors: external_errors,
            };
        }

        let mut parser_blocking = Vec::new();
        let mut deferred = Vec::new();
        let mut asynchronous = Vec::new();
        for script in discovery.scripts {
            match script.scheduling {
                ScriptScheduling::ParserBlocking => parser_blocking.push(script),
                ScriptScheduling::Defer => deferred.push(script),
                ScriptScheduling::Async => asynchronous.push(script),
            }
        }
        parser_blocking.sort_by_key(|script| script.source_order);
        deferred.sort_by_key(|script| script.source_order);

        let mut queued = Vec::new();
        let mut errors = Vec::new();
        for script in parser_blocking
            .into_iter()
            .chain(asynchronous)
            .chain(deferred)
        {
            queue_discovered_inline_script(self, script, base_url, &mut queued, &mut errors);
        }
        DocumentScriptQueue {
            revision: discovery.revision,
            queued,
            diagnostics: discovery.diagnostics,
            errors,
        }
    }

    /// Run the focusing steps (HTML §6.6.3) for `target` and fire the
    /// `blur`/`focusout`/`focus`/`focusin` events through the page's script
    /// realm.
    ///
    /// The focusing steps are synchronous in the specification, so this runs
    /// the events immediately rather than queueing a task. A non-focusable
    /// target is ignored, and a target whose shadow host delegates focus hands
    /// focus to the delegate; either way the returned transition reports what
    /// the document ended up with.
    ///
    /// # Errors
    ///
    /// Returns the typed error of a focus listener that throws.
    pub fn focus_element(&mut self, target: NodeId) -> Result<FocusTransition, JsError> {
        let previous = self.document.dom().focused_element();
        self.runtime
            .focus_element(self.document.dom_mut(), target)?;
        Ok(FocusTransition {
            previous,
            current: self.document.dom().focused_element(),
        })
    }

    /// Run the unfocusing steps for the focused element, if the document has
    /// one, firing `blur` and `focusout` with the same synchronous rules as
    /// [`Self::focus_element`].
    ///
    /// # Errors
    ///
    /// Returns the typed error of a focus listener that throws.
    pub fn blur_focused(&mut self) -> Result<FocusTransition, JsError> {
        let previous = self.document.dom().focused_element();
        if let Some(target) = previous {
            self.runtime.blur_element(self.document.dom_mut(), target)?;
        }
        Ok(FocusTransition {
            previous,
            current: self.document.dom().focused_element(),
        })
    }

    /// Move focus one step through the sequential focus order (HTML §6.6.3,
    /// "sequential focus navigation"), running the focusing steps and their
    /// events for the destination.
    ///
    /// Returns a transition whose ends are equal when the document has no
    /// focusable area.
    ///
    /// # Errors
    ///
    /// Returns the typed error of a focus listener that throws.
    pub fn advance_focus(
        &mut self,
        direction: FocusNavigationDirection,
    ) -> Result<FocusTransition, JsError> {
        let previous = self.document.dom().focused_element();
        let Some(target) = sequential_focus_target(self.document.dom(), direction) else {
            return Ok(FocusTransition {
                previous,
                current: previous,
            });
        };
        self.runtime
            .focus_element(self.document.dom_mut(), target)?;
        Ok(FocusTransition {
            previous,
            current: self.document.dom().focused_element(),
        })
    }

    /// Queue typed page work on an explicit task source.
    ///
    /// # Errors
    ///
    /// Returns a typed source-byte or scheduler resource-limit error.
    pub fn queue_task(
        &mut self,
        source: TaskSource,
        task: PageTask,
    ) -> Result<TaskId, PageQueueError> {
        let bytes = self.check_source_capacity(&task)?;
        let id = self.event_loop.queue_task(source, task)?;
        self.retain_source_bytes(bytes);
        self.task_source_bytes.insert(id, bytes);
        Ok(id)
    }

    /// Queue typed page work for the microtask checkpoint after the next task.
    ///
    /// This is the integration point for future promise jobs; the current JS
    /// slice does not create promise microtasks itself.
    ///
    /// # Errors
    ///
    /// Returns a typed source-byte or scheduler resource-limit error.
    pub fn queue_microtask(&mut self, task: PageTask) -> Result<MicrotaskId, PageQueueError> {
        let bytes = self.check_source_capacity(&task)?;
        let id = self.event_loop.queue_microtask(task)?;
        self.retain_source_bytes(bytes);
        self.microtask_source_bytes.insert(id, bytes);
        Ok(id)
    }

    /// Queue a trusted DOM event on the user-interaction task source.
    ///
    /// # Errors
    ///
    /// Returns a typed scheduler resource-limit error.
    pub fn queue_dom_event(&mut self, event: PageDomEvent) -> Result<TaskId, PageQueueError> {
        self.queue_task(TaskSource::UserInteraction, PageTask::DispatchEvent(event))
    }

    /// Queue a trusted, bubbling, cancelable `click` event at an element.
    ///
    /// # Errors
    ///
    /// Returns a typed scheduler resource-limit error.
    pub fn queue_click(&mut self, target: NodeId) -> Result<TaskId, PageQueueError> {
        self.queue_dom_event(
            PageDomEvent::new(target, "click")
                .bubbles(true)
                .cancelable(true)
                .composed(true),
        )
    }

    /// Queue a trusted, bubbling `input` event at an element whose value the
    /// user just changed.
    ///
    /// # Errors
    ///
    /// Returns a typed scheduler resource-limit error.
    pub fn queue_input_event(&mut self, target: NodeId) -> Result<TaskId, PageQueueError> {
        self.queue_dom_event(
            PageDomEvent::new(target, "input")
                .bubbles(true)
                .composed(true),
        )
    }

    /// Queue a trusted cancelable `keydown` event at the document.
    ///
    /// The event targets the document itself, which is the fallback when no
    /// element holds focus; listeners on the path still observe it because
    /// document is the path root. Callers with a focused node use
    /// [`Self::queue_keydown_at`] so the event targets that element.
    ///
    /// # Errors
    ///
    /// Returns a typed scheduler resource-limit error.
    pub fn queue_keydown(&mut self, key: &str) -> Result<TaskId, PageQueueError> {
        self.queue_keydown_at(self.document.dom().document(), key)
    }

    /// Queue a trusted cancelable `keydown` event at a specific page node.
    ///
    /// Native text controls use this target so page listeners can implement
    /// the common Enter-to-submit and autocomplete behaviors. The document
    /// targeted variant remains available for browser shortcuts and callers
    /// that do not have a focused node.
    ///
    /// # Errors
    ///
    /// Returns a typed scheduler resource-limit error.
    pub fn queue_keydown_at(
        &mut self,
        target: NodeId,
        key: &str,
    ) -> Result<TaskId, PageQueueError> {
        let mut event = PageDomEvent::new(target, "keydown")
            .bubbles(true)
            .cancelable(true)
            .composed(true);
        event
            .properties
            .push(("key".to_owned(), JsValue::String(key.into())));
        self.queue_dom_event(event)
    }

    /// Queue a trusted bubbling, cancelable form `submit` event.
    ///
    /// # Errors
    ///
    /// Returns a typed scheduler resource-limit error.
    pub fn queue_submit_event(&mut self, form: NodeId) -> Result<TaskId, PageQueueError> {
        self.queue_dom_event(
            PageDomEvent::new(form, "submit")
                .bubbles(true)
                .cancelable(true),
        )
    }

    /// Advance the virtual clock to `now` and run every ready turn until the
    /// loop is idle or [`MAX_PUMP_TURNS`] turns have executed. Rendering uses
    /// the supplied backends.
    ///
    /// # Errors
    ///
    /// Returns clock errors when `now` moves backwards and invalidation or
    /// script errors exactly as repeated [`Self::run_one_turn`] calls would.
    pub fn pump_until_idle(
        &mut self,
        now: Duration,
        backends: DocumentBackends<'_>,
    ) -> Result<PagePumpOutcome, PageError> {
        self.event_loop.advance_time_to(now)?;
        if !self.has_suspended_checkpoint() {
            self.advance_video_playback();
            self.sync_web_animations(now);
        }
        let mut executed_turns = 0;
        let mut rendered_turns = 0;
        let mut task_results = Vec::new();
        while executed_turns < MAX_PUMP_TURNS {
            let Some(outcome) = self.run_one_turn(backends)? else {
                break;
            };
            executed_turns += 1;
            rendered_turns += usize::from(outcome.render.is_some());
            for execution in outcome.executions {
                if let PageJob::Task { id, .. } = execution.job {
                    task_results.push((id, execution.result));
                }
            }
        }
        // A pure-playback page has no tasks: its frame still needs a raster,
        // and its media event callbacks a checkpoint.
        if self.video_frames_dirty {
            self.render_update(backends);
            rendered_turns += 1;
        }
        if executed_turns > 0 {
            self.sync_web_animations(now);
        }
        self.drain_runtime_microtasks();
        Ok(PagePumpOutcome {
            executed_turns,
            rendered_turns,
            task_results,
        })
    }

    /// [`Self::pump_until_idle`] with the deterministic reference backends.
    ///
    /// # Errors
    ///
    /// Returns clock, invalidation, and script errors as the backend-taking
    /// variant does.
    pub fn pump_until_idle_reference(
        &mut self,
        now: Duration,
    ) -> Result<PagePumpOutcome, PageError> {
        self.pump_until_idle(
            now,
            DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &NoGlyphMasks,
                font_face_installer: None,
            },
        )
    }

    /// Advance the event loop without synchronously laying out or painting.
    ///
    /// The returned outcome still includes task results; a background renderer
    /// can consume the DOM revision after the pump.
    ///
    /// # Errors
    ///
    /// Returns clock, invalidation, and script errors as the rendering variant.
    pub fn pump_until_idle_without_render(
        &mut self,
        now: Duration,
    ) -> Result<PagePumpOutcome, PageError> {
        self.pump_at_most_without_render(now, MAX_PUMP_TURNS)
    }

    /// Whether the Web Animations core still has a running animation.
    #[must_use]
    pub const fn has_active_web_animations(&self) -> bool {
        self.web_animations_active
    }

    /// Tick the self-hosted Web Animations timeline at the page's document
    /// time and report whether animations remain active.
    ///
    /// The tiny script calls the prelude's internal hook. It is deliberately
    /// not a page script: its mutations still go through the ordinary DOM
    /// revision check, but it does not become `document.currentScript`.
    pub fn sync_web_animations(&mut self, now: Duration) -> bool {
        let millis = now.as_secs_f64() * 1000.0;
        let source = format!("__renderTickWebAnimations({millis});");
        match self.runtime.execute(self.document.dom_mut(), &source) {
            Ok(outcome) => {
                self.web_animations_active =
                    matches!(outcome.value, crate::js::JsValue::Boolean(true));
                self.web_animations_active
            }
            Err(error) => {
                eprintln!("web-animation tick failed: {error}");
                self.web_animations_active = false;
                false
            }
        }
    }

    /// Advance the virtual clock and run no more than `turn_budget` turns
    /// without synchronously laying out or painting.
    ///
    /// The per-page FIFO and microtask checkpoint semantics are identical to
    /// [`Self::pump_until_idle_without_render`]. Embeddings use this bounded
    /// form to round-robin pages so one busy realm cannot monopolize the UI
    /// event loop.
    ///
    /// # Errors
    ///
    /// Returns clock, invalidation, and script errors as the unbounded
    /// variant does.
    pub fn pump_at_most_without_render(
        &mut self,
        now: Duration,
        turn_budget: usize,
    ) -> Result<PagePumpOutcome, PageError> {
        self.pump_at_most_without_render_until(now, turn_budget, None)
    }

    /// Pump at most `turn_budget` turns, checking the deadline between tasks
    /// and microtasks. Individual callbacks always run to completion. A yield
    /// can return zero completed turns with a suspended checkpoint. The next
    /// pump resumes that checkpoint before any other task. Unwatched user
    /// interactions stay synchronous for hosts that consume defaults inline.
    ///
    /// # Errors
    ///
    /// Returns an invalidation lineage error from one of the turns.
    pub fn pump_at_most_without_render_until(
        &mut self,
        now: Duration,
        turn_budget: usize,
        deadline: Option<Instant>,
    ) -> Result<PagePumpOutcome, PageError> {
        self.pump_at_most_without_render_until_task(now, turn_budget, deadline, None)
    }

    /// Pump without rendering, optionally returning immediately after the
    /// specified task has completed its microtask checkpoint. The embedding
    /// can then perform the event's native default action before subsequent
    /// user-interaction tasks. The ordinary turn/time limits remain in force.
    ///
    /// # Errors
    /// Returns the same errors as the ordinary bounded pump.
    pub fn pump_at_most_without_render_until_task(
        &mut self,
        now: Duration,
        turn_budget: usize,
        deadline: Option<Instant>,
        stop_after: Option<TaskId>,
    ) -> Result<PagePumpOutcome, PageError> {
        self.event_loop.advance_time_to(now)?;
        // Presentation clocks advance even without a raster; the frame store
        // marks itself dirty for the next rendering pass.
        if !self.has_suspended_checkpoint() {
            self.advance_video_playback();
            // Avoid introducing an animation callback between promise jobs.
            self.sync_web_animations(now);
        }
        let mut executed_turns = 0;
        let mut rendered_turns = 0;
        let mut task_results = Vec::new();
        while executed_turns < turn_budget {
            if executed_turns > 0 && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break;
            }
            let Some(outcome) = self.run_turn_slice(None, deadline, stop_after)? else {
                break;
            };
            executed_turns += 1;
            rendered_turns += usize::from(outcome.render.is_some());
            let mut reached_task = false;
            for execution in outcome.executions {
                if let PageJob::Task { id, .. } = execution.job {
                    reached_task |= stop_after == Some(id);
                    task_results.push((id, execution.result));
                }
            }
            if reached_task {
                break;
            }
        }
        if !self.has_suspended_checkpoint() {
            self.drain_runtime_microtasks();
        }
        Ok(PagePumpOutcome {
            executed_turns,
            rendered_turns,
            task_results,
        })
    }

    /// Whether any task, timer, or microtask still awaits execution.
    #[must_use]
    pub fn has_pending_work(&self) -> bool {
        self.event_loop.pending_task_count() > 0
            || self.event_loop.pending_timer_count() > 0
            || self.event_loop.pending_microtask_count() > 0
            || self.runtime.has_pending_media_jobs()
            || self.runtime.has_unqueued_finalization_cleanup()
    }

    /// Run the runtime's queued microtasks now, outside a page task.
    ///
    /// Dynamic-import settlement happens in the embedding's network poll, so
    /// its promise reactions have no task to attach their checkpoint to. This
    /// drains them in order until the chain is empty.
    pub fn drain_pending_microtasks(&mut self) {
        self.drain_runtime_microtasks();
    }

    /// Whether a task or microtask is ready to run immediately.
    #[must_use]
    pub fn has_pending_immediate_work(&self) -> bool {
        self.event_loop.ready_task_count() > 0
            || self.event_loop.pending_microtask_count() > 0
            || self.runtime.has_pending_media_jobs()
            || self.runtime.has_unqueued_finalization_cleanup()
    }

    /// Drain network transfers queued by `fetch()`/`XMLHttpRequest` since the
    /// last call. The embedding executes each request on its own transport
    /// and completes it by id through [`Self::queue_fetch_response`].
    #[must_use]
    pub fn take_pending_fetch_requests(&mut self) -> Vec<PendingFetch> {
        self.runtime.take_pending_fetch_requests()
    }

    /// Discover connected frames before deciding whether the parent load
    /// event is ready, and admit any new internal frame timers to the page.
    #[must_use]
    pub fn prepare_connected_frames(&mut self) -> bool {
        let waiting = self
            .runtime
            .prepare_connected_frames(self.document.dom_mut());
        self.schedule_runtime_timers();
        waiting
    }

    /// Whether the runtime still holds undrained `fetch()`/XHR requests.
    #[must_use]
    pub fn pending_fetch_queue_empty(&self) -> bool {
        self.runtime.pending_fetch_queue_empty()
    }

    /// Drain dynamic `import()` requests that need the embedding's
    /// asynchronous loader.
    #[must_use]
    pub fn take_pending_module_loads(&mut self) -> Vec<PendingModuleLoad> {
        self.runtime.take_pending_module_loads()
    }

    /// Whether a dynamic import still waits for the embedding.
    #[must_use]
    pub fn pending_module_load_queue_empty(&self) -> bool {
        self.runtime.pending_module_load_queue_empty()
    }

    /// Recheck that an asynchronous module graph is still permitted by its
    /// original browsing context, before handing off a new fetch round.
    pub fn pending_module_load_allowed(&mut self, id: u64) -> bool {
        self.runtime
            .pending_module_load_allowed(self.document.dom_mut(), id)
    }

    /// Return true when this exact active child's graph is already loading
    /// or has a real prior result. The embedding need not fetch it again.
    pub fn reuse_child_module_graph(&mut self, id: u64, exact_url: &str) -> bool {
        self.runtime
            .reuse_child_module_graph(self.document.dom_mut(), id, exact_url)
    }

    /// Declare a fetched dynamic-import graph and settle its promise.
    ///
    /// # Errors
    ///
    /// Graph declaration, link and evaluation failures reject the import
    /// promise in its initiating realm.
    pub fn resolve_dynamic_import(
        &mut self,
        id: u64,
        entry_key: &str,
        units: &[DynamicModuleUnit],
    ) -> Result<(), JsError> {
        self.runtime
            .resolve_dynamic_import(self.document.dom_mut(), id, entry_key, units)
    }

    /// Reject a dynamic import whose fetch or resolution failed.
    pub fn reject_dynamic_import(&mut self, id: u64, message: impl Into<String>) {
        self.runtime.reject_dynamic_import(id, message);
    }

    /// Reject a dynamic module with the original typed parser/loader error.
    pub fn reject_dynamic_import_error(&mut self, id: u64, error: &JsError) {
        self.runtime.reject_dynamic_import_error(id, error);
    }

    /// Schedule a completed network transfer without executing JavaScript on
    /// the network poller's stack. The runtime roots outstanding requests
    /// until the corresponding task runs. Dropping the page drops the task.
    ///
    /// # Errors
    ///
    /// Returns the scheduler's queue limit error when no task slot is free.
    pub fn queue_fetch_response(
        &mut self,
        id: u64,
        outcome: Result<FetchOutcome, String>,
    ) -> Result<TaskId, PageQueueError> {
        self.queue_task(
            TaskSource::Networking,
            PageTask::FetchResponse { id, outcome },
        )
    }

    /// Complete one queued network transfer previously drained from
    /// [`Self::take_pending_fetch_requests`].
    ///
    /// Unknown ids are ignored silently: the page may have navigated between
    /// queueing and settling. Settlement callbacks (promise reactions and
    /// XHR completion events) run synchronously here, exactly as a microtask
    /// cascade would, so the page is never left with stalled microtask state
    /// between turns. Hosts with a time budget should use
    /// [`Self::queue_fetch_response`] instead.
    ///
    /// # Errors
    ///
    /// Propagates errors thrown inside a settlement callback, except promise
    /// rejections which stay contained like in ordinary microtask execution.
    pub fn settle_fetch(
        &mut self,
        id: u64,
        outcome: Result<FetchOutcome, String>,
    ) -> Result<(), JsError> {
        deliver_fetch_response(&mut self.runtime, self.document.dom_mut(), id, outcome);
        while let Some(microtask) = self.runtime.take_next_microtask() {
            self.runtime
                .invoke_microtask(self.document.dom_mut(), microtask)?;
        }
        if !self.event_loop.has_suspended_checkpoint()
            && self.event_loop.pending_microtask_count() == 0
        {
            self.runtime.clear_kept_objects();
        }
        // A worker script started by this settlement may have registered
        // timers or internal tasks. They must enter the page event loop now,
        // because there is no surrounding runnable to drain them.
        self.schedule_runtime_timers();
        Ok(())
    }

    /// Move timer requests queued by script into the page event loop. This is
    /// the same scheduling the runnable path performs; settlement started
    /// outside a runnable (a worker script load) needs it too.
    fn schedule_runtime_timers(&mut self) {
        for request in self.runtime.take_pending_timer_requests() {
            match request {
                TimerRequest::Schedule { id, delay_ms } => {
                    let delay = timer_delay_duration(delay_ms);
                    if let Ok(timer_id) = self.event_loop.set_timeout(delay, PageTask::Timer { id })
                    {
                        self.js_timers.insert(id, timer_id);
                    } else {
                        self.runtime.abandon_unqueued_finalization_cleanup(id);
                    }
                }
                TimerRequest::Cancel { id } => {
                    self.js_timers.remove(&id);
                    self.event_loop.cancel_timers(
                        |payload| matches!(payload, PageTask::Timer { id: pending } if *pending == id),
                    );
                }
            }
        }
    }

    /// Virtual-clock instant of the earliest pending timer, if any.
    #[must_use]
    pub fn next_wake_deadline(&self) -> Option<Duration> {
        let next_media = self
            .runtime
            .has_playing_video()
            .then(|| self.event_loop.now() + self.runtime.media_wake_interval());
        self.event_loop
            .next_timer_deadline()
            .into_iter()
            .chain(next_media)
            .chain(
                self.runtime
                    .has_unqueued_finalization_cleanup()
                    .then(|| self.event_loop.now()),
            )
            .min()
    }

    /// Advance the page's virtual clock to `now` without running a turn.
    ///
    /// Embeddings that sleep between pumps must move the clock themselves;
    /// otherwise scheduled timers never become due.
    ///
    /// # Errors
    ///
    /// Returns [`PageError::Clock`] when `now` is earlier than the current
    /// virtual instant.
    pub fn advance_time_to(&mut self, now: Duration) -> Result<(), PageError> {
        self.event_loop.advance_time_to(now)?;
        Ok(())
    }

    /// Border-box geometry for a DOM node from the latest completed layout,
    /// in CSS pixels relative to the page origin.
    #[must_use]
    pub fn element_rect(&self, node: NodeId) -> Option<ElementRect> {
        self.geometry_index.get(&node.as_u64()).copied()
    }

    /// Run one event-loop turn with deterministic reference rendering.
    ///
    /// # Errors
    ///
    /// Returns an invalidation lineage error. Individual JavaScript failures
    /// are retained in [`PageTurnOutcome::executions`] because a failed script
    /// may already have mutated the DOM.
    pub fn run_one_turn_reference(&mut self) -> Result<Option<PageTurnOutcome>, PageError> {
        self.run_one_turn_with_backends(Some(DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        }))
    }

    /// Run one event-loop turn without doing synchronous layout or painting.
    ///
    /// Embeddings with a background renderer can use this path to keep their
    /// event thread responsive while still advancing tasks, microtasks, timers,
    /// and the DOM invalidation cursor.
    ///
    /// # Errors
    ///
    /// Returns an invalidation lineage error or a clock error.
    pub fn run_one_turn_without_render(&mut self) -> Result<Option<PageTurnOutcome>, PageError> {
        self.run_one_turn_with_backends(None)
    }

    /// Run a single turn with a cooperative deadline, retaining the full
    /// execution list across slices. Hosts that need per-microtask diagnostics
    /// can use this instead of the summarized bounded pump. On `Ok(None)`,
    /// check [`Self::has_suspended_checkpoint`] to distinguish a yield from
    /// an idle queue. A watched user-interaction task can yield because its
    /// native default action waits for the host to receive the completed turn.
    ///
    /// # Errors
    /// Returns an invalidation lineage error from the completed turn.
    pub fn run_one_turn_without_render_until(
        &mut self,
        deadline: Option<Instant>,
        watched_task: Option<TaskId>,
    ) -> Result<Option<PageTurnOutcome>, PageError> {
        self.run_turn_slice(None, deadline, watched_task)
    }

    /// Run task -> microtask checkpoint -> rendering opportunity.
    ///
    /// # Errors
    ///
    /// Returns an invalidation lineage error. Script failures remain explicit
    /// per execution in the successful turn result.
    #[allow(
        clippy::too_many_lines,
        reason = "one turn interleaves tasks, microtasks and painting in a fixed order"
    )]
    pub fn run_one_turn(
        &mut self,
        backends: DocumentBackends<'_>,
    ) -> Result<Option<PageTurnOutcome>, PageError> {
        self.run_one_turn_with_backends(Some(backends))
    }

    /// DOM §4.2.2.5: fire `slotchange` for every slot whose assigned nodes
    /// changed since the previous turn. The event bubbles but is neither
    /// cancelable nor composed.
    ///
    /// Assignment is derived from the tree, not stored, so the page keeps the
    /// last snapshot. A listener that changes assignment again is given a
    /// bounded number of follow-up rounds; without a bound a listener that
    /// toggles its own slot would keep the turn alive forever.
    fn dispatch_slot_changes(&mut self, executions: &mut Vec<PageExecution>) {
        const MAX_ROUNDS: usize = 8;
        for _ in 0..MAX_ROUNDS {
            let current = self.document.dom().slot_assignment_snapshot();
            if current == self.slot_assignments {
                return;
            }
            let previous: BTreeMap<NodeId, Vec<NodeId>> =
                self.slot_assignments.iter().cloned().collect();
            let changed: Vec<NodeId> = current
                .iter()
                .filter(|(slot, assigned)| {
                    previous
                        .get(slot)
                        // A slot that just appeared assigned nothing has not
                        // changed anything observable.
                        .map_or(!assigned.is_empty(), |old| old != assigned)
                })
                .map(|(slot, _)| *slot)
                .collect();
            self.slot_assignments = current;
            if changed.is_empty() {
                return;
            }
            for slot in changed {
                let from_revision = self.document.dom().revision();
                let result = self.runtime.dispatch_dom_event(
                    self.document.dom_mut(),
                    slot,
                    "slotchange",
                    true,
                    false,
                    false,
                    &[],
                );
                let to_revision = self.document.dom().revision();
                executions.push(PageExecution {
                    job: PageJob::SlotChange { slot },
                    result: result.map(|not_canceled| ScriptOutcome {
                        value: JsValue::Boolean(not_canceled),
                        from_revision,
                        to_revision,
                    }),
                });
            }
        }
    }

    fn run_one_turn_with_backends(
        &mut self,
        backends: Option<DocumentBackends<'_>>,
    ) -> Result<Option<PageTurnOutcome>, PageError> {
        self.run_turn_slice(backends, None, None)
    }

    #[allow(clippy::too_many_lines)]
    fn run_turn_slice(
        &mut self,
        backends: Option<DocumentBackends<'_>>,
        deadline: Option<Instant>,
        watched_task: Option<TaskId>,
    ) -> Result<Option<PageTurnOutcome>, PageError> {
        if !self.has_suspended_checkpoint() {
            self.advance_video_playback();
        }
        if self.runtime.has_unqueued_finalization_cleanup() {
            self.schedule_runtime_timers();
        }
        let mut executions = std::mem::take(&mut self.suspended_executions);
        let event_loop = &mut self.event_loop;
        let runtime = &mut self.runtime;
        let document = &mut self.document;
        let task_source_bytes = &mut self.task_source_bytes;
        let microtask_source_bytes = &mut self.microtask_source_bytes;
        let queued_source_bytes = &mut self.queued_source_bytes;
        let js_timers = &mut self.js_timers;

        let Some(event_loop_outcome) =
            event_loop.run_one_turn_until(document.dom_mut(), |task| {
                (task.source != TaskSource::UserInteraction || watched_task == Some(task.id))
                    && deadline.is_some_and(|limit| Instant::now() >= limit)
            }, |runnable, scheduler, dom| {
                // Callbacks of microtasks queued behind this runnable live
                // only in the event loop; register them as collector roots.
                let media_task_limit = if runtime.uses_media_source_tasks() { usize::MAX } else { 0 };
                runtime.set_external_microtask_roots(
                    scheduler.microtask_payloads().chain(scheduler.ready_task_payloads().take(media_task_limit)).filter_map(|payload| match payload {
                        PageTask::JsMicrotask(microtask) => Some(microtask),
                        _ => None,
                    }),
                );
                let (job, task, bytes) = match runnable {
                    Runnable::Task {
                        id,
                        source,
                        payload,
                    } => (
                        PageJob::Task { id, source },
                        payload,
                        task_source_bytes.remove(&id).unwrap_or_default(),
                    ),
                    Runnable::Microtask { id, payload } => (
                        PageJob::Microtask { id },
                        payload,
                        microtask_source_bytes.remove(&id).unwrap_or_default(),
                    ),
                };
                *queued_source_bytes = queued_source_bytes.saturating_sub(bytes);
                let result = match task {
                    PageTask::Timer { id } => {
                        let from_revision = dom.revision();
                        let (next_period, fired) = runtime.fire_timer_reporting(dom, id);
                        if let Some(delay_ms) = next_period {
                            // Intervals re-arm from their registration period, even
                            // when this run's callback threw.
                            let delay = timer_delay_duration(delay_ms);
                            if let Ok(timer_id) =
                                scheduler.set_timeout(delay, PageTask::Timer { id })
                            {
                                js_timers.insert(id, timer_id);
                            }
                        }
                        fired.map(|()| ScriptOutcome {
                            value: JsValue::Undefined,
                            from_revision,
                            to_revision: dom.revision(),
                        })
                    }
                    task => execute_task(runtime, dom, task),
                };
                executions.push(PageExecution { job, result });
                let mut timer_requests = runtime.take_pending_timer_requests().into_iter();
                while let Some(request) = timer_requests.next() {
                    match request {
                        TimerRequest::Schedule { id, delay_ms } => {
                            let delay = timer_delay_duration(delay_ms);
                            match scheduler.set_timeout(delay, PageTask::Timer { id }) {
                                Ok(timer_id) => {
                                    js_timers.insert(id, timer_id);
                                }
                                Err(error) => {
                                    runtime.abandon_unqueued_finalization_cleanup(id);
                                    // The bounded scheduler drops the rest of these
                                    // undelivered requests; only queued finalization
                                    // roots are explicitly released here.
                                    for remaining in timer_requests {
                                        if let TimerRequest::Schedule { id, .. } = remaining {
                                            runtime.abandon_unqueued_finalization_cleanup(id);
                                        }
                                    }
                                    if let Some(execution) = executions.last_mut()
                                        && execution.result.is_ok()
                                    {
                                        execution.result = Err(JsError::resource(format!(
                                            "could not schedule JavaScript timer: {error}"
                                        )));
                                    }
                                    break;
                                }
                            }
                        }
                        TimerRequest::Cancel { id } => {
                            js_timers.remove(&id);
                            scheduler
                                .cancel_timers(|payload| matches!(payload, PageTask::Timer { id: pending } if *pending == id));
                        }
                    }
                }
                let mut jobs = runtime.take_pending_microtasks().into_iter();
                while let Some(job) = jobs.next() {
                    if job.is_media_source_task() {
                        if let Ok(id) = scheduler.queue_task(TaskSource::MediaElement, PageTask::JsMicrotask(job.clone())) {
                            task_source_bytes.insert(id, 0);
                        } else {
                            runtime.restore_pending_jobs(std::iter::once(job).chain(jobs).collect());
                            break;
                        }
                    } else {
                        match scheduler.queue_microtask(PageTask::JsMicrotask(job)) {
                            Ok(id) => { microtask_source_bytes.insert(id, 0); }
                            Err(error) => {
                                if let Some(execution) = executions.last_mut()
                                    && execution.result.is_ok()
                                {
                                    execution.result = Err(JsError::resource(format!("could not schedule JavaScript microtask: {error}")));
                                }
                                runtime.restore_pending_jobs(jobs.filter(JsMicrotask::is_media_source_task).collect());
                                break;
                            }
                        }
                    }
                }
                if runtime.uses_media_source_tasks() {
                runtime.set_external_microtask_roots(
                    scheduler.microtask_payloads().chain(scheduler.ready_task_payloads())
                        .filter_map(|payload| if let PageTask::JsMicrotask(job) = payload { Some(job) } else { None })
                );
                }
            })
        else {
            if event_loop.has_suspended_checkpoint() {
                self.suspended_executions = executions;
                // The last callback may have queued new jobs after its GC
                // roots were installed. The host can collect before resuming.
                self.refresh_runtime_job_roots();
            }
            return Ok(None);
        };

        if matches!(
            event_loop_outcome.microtasks,
            MicrotaskCheckpoint::ResourceLimitReached { .. }
        ) {
            let discarded_bytes = microtask_source_bytes
                .values()
                .copied()
                .fold(0_usize, usize::saturating_add);
            *queued_source_bytes = queued_source_bytes.saturating_sub(discarded_bytes);
            microtask_source_bytes.clear();
        }

        // The checkpoint drained (or discarded) every microtask; the external
        // root set is stale from here on.
        // ClearKeptObjects is an HTML microtask-checkpoint step, not a
        // per-callback operation. A time-sliced checkpoint returns above.
        self.runtime.clear_kept_objects();
        if self.runtime.uses_media_source_tasks() {
            self.refresh_runtime_job_roots();
        } else {
            self.runtime
                .set_external_microtask_roots(std::iter::empty());
        }
        self.sync_script_title();
        self.dispatch_slot_changes(&mut executions);
        self.sync_script_title();
        let invalidation = self.invalidation.take(self.document.dom())?;
        let canvas_changed = self.canvas.engine().borrow().has_changes();
        // Grafting a frame's document does not record a DOM mutation in the
        // embedding tree, and replacing a frame can change the child root
        // without changing the iframe element, so frame membership is its own
        // rendering invalidation.
        let frames_changed = self.runtime.frame_documents() != self.rendered_frame_documents;
        let render = (!invalidation.is_empty()
            || self.video_frames_dirty
            || canvas_changed
            || frames_changed)
            .then(|| backends.map(|backends| self.render_update(backends)))
            .flatten();
        Ok(Some(PageTurnOutcome {
            event_loop: event_loop_outcome,
            executions,
            invalidation,
            render,
        }))
    }

    /// Advance every video presentation clock to the current virtual
    /// instant and refresh the frame store the render path consumes.
    ///
    /// Publications from the runtime replace each bound element's frame (or
    /// clear it); frame entries for nodes no longer published are dropped so
    /// removed elements and collected `Video` objects release their pixels.
    /// Media event callbacks queued by the step join the next microtask
    /// checkpoint.
    fn advance_video_playback(&mut self) {
        static VIDEO_PROFILE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let now = self.event_loop.now();
        let profile =
            *VIDEO_PROFILE.get_or_init(|| std::env::var_os("RENDER_VIDEO_PROFILE").is_some());
        let started = profile.then(std::time::Instant::now);
        let publications = self
            .runtime
            .advance_video_playback(self.document.dom(), now);
        let runtime_elapsed = started.map(|started| started.elapsed());
        let limits = ImageLimits::default();
        let publication_started = profile.then(std::time::Instant::now);
        let mut changed_frames = 0usize;
        let mut live: BTreeMap<NodeId, bool> = BTreeMap::new();
        for publication in publications {
            live.insert(publication.node, true);
            if !publication.changed {
                continue;
            }
            let applied = match &publication.frame {
                Some(frame) => match frame {
                    render_js::video::present::PaintVideoFrame::Rgba(frame) => {
                        DecodedImage::from_video_rgba8(frame.width, frame.height, &frame.bytes).ok()
                    }
                    render_js::video::present::PaintVideoFrame::Planar(frame) => Some(
                        DecodedImage::from_planar_video(std::sync::Arc::clone(frame)),
                    ),
                }
                .and_then(|image| {
                    self.video_frames
                        .set_video_frame(publication.node, &publication.media_url, image, limits)
                        .ok()
                })
                .map(|_| ()),
                None => self
                    .video_frames
                    .remove_video_frame(publication.node)
                    .map(|_| ()),
            };
            if applied.is_some() {
                self.video_frames_dirty = true;
                changed_frames += 1;
            }
        }
        if changed_frames > 0
            && let (Some(runtime_elapsed), Some(publication_started)) =
                (runtime_elapsed, publication_started)
        {
            eprintln!(
                "render-video-profile publication changed={} runtime_us={} image_us={}",
                changed_frames,
                runtime_elapsed.as_micros(),
                publication_started.elapsed().as_micros()
            );
        }
        for node in self.video_frames.video_frame_nodes() {
            if !live.contains_key(&node) {
                self.video_frames.remove_video_frame(node);
                self.video_frames_dirty = true;
            }
        }
        // HTML media-element events have their own task source. The
        // presentation clock runs even on an otherwise idle page, so placing
        // these events in a checkpoint that needs an unrelated ready task
        // would strand seeking/seeked and batch timeupdate until a later click.
        // Preserve the original checkpoint route for unrelated runtime jobs.
        let mut jobs = self.runtime.take_pending_microtasks().into_iter();
        while let Some(job) = jobs.next() {
            if job.is_media_source_task() {
                if self
                    .queue_task(TaskSource::MediaElement, PageTask::JsMicrotask(job.clone()))
                    .is_err()
                {
                    self.runtime
                        .restore_pending_jobs(std::iter::once(job).chain(jobs).collect());
                    break;
                }
            } else {
                let queued = match job {
                    JsMicrotask::MediaElementEvent(node, event_type) => self
                        .queue_task(
                            TaskSource::MediaElement,
                            PageTask::DispatchEvent(PageDomEvent::new(node, &event_type)),
                        )
                        .is_ok(),
                    other => self.queue_microtask(PageTask::JsMicrotask(other)).is_ok(),
                };
                if !queued {
                    self.runtime.restore_pending_jobs(
                        jobs.filter(JsMicrotask::is_media_source_task).collect(),
                    );
                    break;
                }
            }
        }
        self.refresh_runtime_job_roots();
    }

    /// Invoke the runtime's still-pending microtasks directly (media event
    /// callbacks queued outside any task), mirroring the settle path.
    ///
    /// Handler failures are contained: a throwing `ontimeupdate` must not
    /// abort the pump that is advancing playback.
    fn drain_runtime_microtasks(&mut self) {
        let mut completed = true;
        while let Some(microtask) = self.runtime.take_next_microtask() {
            if microtask.is_media_source_task() {
                if self
                    .queue_task(
                        TaskSource::MediaElement,
                        PageTask::JsMicrotask(microtask.clone()),
                    )
                    .is_err()
                {
                    let mut jobs = vec![microtask];
                    jobs.extend(self.runtime.take_pending_microtasks());
                    self.runtime.restore_pending_jobs(jobs);
                    completed = false;
                    break;
                }
                continue;
            }
            if let Err(error) = self
                .runtime
                .invoke_microtask(self.document.dom_mut(), microtask)
            {
                eprintln!("render-core microtask failed: {error}");
            }
        }
        if completed
            && !self.event_loop.has_suspended_checkpoint()
            && self.event_loop.pending_microtask_count() == 0
        {
            self.runtime.clear_kept_objects();
        }
        self.refresh_runtime_job_roots();
    }

    fn check_source_capacity(&self, task: &PageTask) -> Result<usize, PageQueueError> {
        let bytes = task.source_bytes();
        if bytes > self.max_script_source_bytes {
            return Err(PageQueueError::ScriptSourceLimit {
                bytes,
                limit: self.max_script_source_bytes,
            });
        }
        if self
            .queued_source_bytes
            .checked_add(bytes)
            .is_none_or(|total| total > self.limits.max_queued_script_bytes)
        {
            return Err(PageQueueError::QueuedSourceBytesLimit {
                current: self.queued_source_bytes,
                additional: bytes,
                limit: self.limits.max_queued_script_bytes,
            });
        }
        Ok(bytes)
    }

    fn retain_source_bytes(&mut self, bytes: usize) {
        self.queued_source_bytes = self.queued_source_bytes.saturating_add(bytes);
    }

    fn render_update(&mut self, backends: DocumentBackends<'_>) -> PageRenderUpdate {
        self.publish_canvas_bitmaps();
        let frame_documents = self.runtime.frame_documents();
        let previous = self.snapshot.as_ref();
        let previous_revision = previous.map(|snapshot| snapshot.revision);
        let next = self.document.render_with_images_and_frames(
            self.render_options,
            backends,
            &self.video_frames,
            &frame_documents,
        );
        self.rendered_frame_documents = frame_documents;
        self.video_frames_dirty = false;
        let display_list_diff =
            previous.map(|snapshot| next.display.list.diff(&snapshot.display.list));
        let revision = next.revision;
        self.snapshot = Some(next);
        self.refresh_geometry_index();
        PageRenderUpdate {
            previous_revision,
            revision,
            display_list_diff,
        }
    }

    /// Publish the bitmap of every canvas script drew into since the last
    /// render, so that the paint path reads the pixels as they are now.
    fn publish_canvas_bitmaps(&mut self) -> bool {
        let changed = self
            .canvas
            .engine()
            .borrow_mut()
            .take_changed_elements(self.document.dom());
        let mut published = false;
        for (node, width, height, rgba) in changed {
            let Ok(image) = DecodedImage::from_rgba8(width, height, &rgba) else {
                continue;
            };
            if self
                .video_frames
                .set_canvas_bitmap(node, image, ImageLimits::default())
                .is_ok()
            {
                self.video_frames_dirty = true;
                published = true;
            }
        }
        published
    }

    /// Publish pixels script drew into canvas bitmaps, and return whether any
    /// bitmap changed along with a snapshot of the live canvas and video-frame
    /// image store.
    ///
    /// An embedder whose rendering happens outside this page (the native
    /// browser renders a `Document` clone on a worker) drains changes with
    /// this before building its render input. Without it the canvas engine
    /// retains the pixels and the normal image store never sees them, which
    /// is how a page's `<canvas>` draws into nothing on screen.
    pub fn publish_render_resources(&mut self) -> (bool, ImageResources) {
        let changed = self.publish_canvas_changes();
        (changed, self.video_frames.clone())
    }

    /// Publish canvas pixels into the image store and report whether that
    /// changed a bitmap, without copying the store. An embedder that renders
    /// elsewhere uses this on every turn to know a repaint is due.
    pub fn publish_canvas_changes(&mut self) -> bool {
        self.publish_canvas_bitmaps();
        std::mem::take(&mut self.video_frames_dirty)
    }

    /// Capture border-box geometry from the latest layout and publish it to
    /// both this page's index and the script runtime. Geometry visible to
    /// script is therefore at most one render turn stale.
    fn refresh_geometry_index(&mut self) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            self.geometry_index.clear();
            self.runtime.install_element_geometry(BTreeMap::new());
            self.runtime.clear_computed_styles();
            return;
        };
        let metrics = crate::document::element_metrics_from_layout(&snapshot.layout.fragments);
        self.geometry_index = metrics
            .iter()
            .map(|(&node, metrics)| (node, metrics.border))
            .collect();
        let projection = crate::document::viewport_geometry_projection(
            self.document.dom(),
            &snapshot.formatting,
            &snapshot.styles,
            &snapshot.layout.fragments,
        );
        self.runtime.install_element_metrics_with_projection(
            snapshot.revision,
            metrics,
            projection,
        );
        self.runtime
            .install_computed_styles(snapshot.revision, &snapshot.styles);
    }
}

fn queue_discovered_inline_script(
    page: &mut Page,
    script: ClassicScript,
    base_url: &Url,
    queued: &mut Vec<TaskId>,
    errors: &mut Vec<DocumentScriptQueueError>,
) {
    let ScriptSource::Inline { source } = script.source else {
        unreachable!("external scripts are rejected before queuing begins");
    };
    let result = if script.module {
        queue_inline_module(page, &source, base_url, script.source_order)
    } else {
        page.queue_script(source)
            .map_err(|error| DocumentScriptQueueError::Queue {
                owner: script.owner,
                source_order: script.source_order,
                error,
            })
    };
    match result {
        Ok(id) => queued.push(id),
        Err(error) => errors.push(match error {
            DocumentScriptQueueError::Module { message, .. } => DocumentScriptQueueError::Module {
                owner: script.owner,
                source_order: script.source_order,
                message,
            },
            other => other,
        }),
    }
}

/// Queue an inline module that imports nothing. A module with imports needs
/// the browser resource loader to build its graph.
fn queue_inline_module(
    page: &mut Page,
    source: &str,
    base_url: &Url,
    source_order: usize,
) -> Result<TaskId, DocumentScriptQueueError> {
    let module_error = |message: String| DocumentScriptQueueError::Module {
        owner: page.document.dom().document(),
        source_order,
        message,
    };
    let compiled = CompiledScript::compile_module(source, &RuntimeLimits::default())
        .map_err(|error| module_error(format!("module script failed to compile: {error}")))?;
    let mut graph = ModuleGraph::new();
    let key = format!("{}#inline-module-{source_order}", module_key(base_url));
    graph.add(&key, base_url.clone(), compiled);
    if let Some(pending) = graph.take_pending().first() {
        return Err(module_error(format!(
            "module script imports {pending}, which requires the browser resource loader"
        )));
    }
    let entry = graph.entry(&key).expect("module was just added");
    page.queue_task(TaskSource::DomManipulation, PageTask::Module(entry))
        .map_err(|error| DocumentScriptQueueError::Queue {
            owner: page.document.dom().document(),
            source_order,
            error,
        })
}

fn timer_delay_duration(delay_ms: f64) -> Duration {
    let clamped = delay_ms.max(0.0);
    Duration::from_secs_f64(clamped / 1000.0)
}

fn deliver_fetch_response(
    runtime: &mut JsRuntime,
    dom: &mut Dom,
    id: u64,
    outcome: Result<FetchOutcome, String>,
) {
    if runtime.is_pending_video_fetch(id) {
        runtime.settle_video_fetch(dom, id, outcome);
    } else {
        runtime.settle_fetch(dom, id, outcome);
    }
}

fn execute_task(
    runtime: &mut JsRuntime,
    dom: &mut crate::dom::Dom,
    task: PageTask,
) -> Result<ScriptOutcome, JsError> {
    match task {
        PageTask::Script(source) => runtime.execute(dom, &source),
        PageTask::CompiledScript(script) => runtime.execute_compiled(dom, &script),
        PageTask::ParserScript(source, owner) => {
            runtime.execute_parser_script(dom, &source, None, owner)
        }
        PageTask::CompiledParserScript(script, owner) => {
            runtime.execute_parser_compiled_script(dom, &script, owner)
        }
        PageTask::Module(entry) => {
            for unit in &entry.units {
                if !runtime.has_module(&unit.key) {
                    runtime.declare_module(&unit.key, &unit.compiled, unit.resolutions.clone())?;
                }
            }
            runtime.evaluate_module(dom, &entry.key)
        }
        PageTask::FetchResponse { id, outcome } => {
            let from_revision = dom.revision();
            deliver_fetch_response(runtime, dom, id, outcome);
            Ok(ScriptOutcome {
                value: JsValue::Undefined,
                from_revision,
                to_revision: dom.revision(),
            })
        }
        PageTask::JsMicrotask(microtask) => {
            let from_revision = dom.revision();
            runtime
                .invoke_microtask(dom, microtask)
                .map(|value| ScriptOutcome {
                    value,
                    from_revision,
                    to_revision: dom.revision(),
                })
        }
        PageTask::DispatchEvent(event) => {
            let from_revision = dom.revision();
            let properties = event
                .properties
                .iter()
                .map(|(name, value)| (name.as_str(), value.clone()))
                .collect::<Vec<_>>();
            let not_canceled = runtime.dispatch_dom_event(
                dom,
                event.target,
                &event.event_type,
                event.bubbles,
                event.cancelable,
                event.composed,
                &properties,
            )?;
            Ok(ScriptOutcome {
                value: JsValue::Boolean(not_canceled),
                from_revision,
                to_revision: dom.revision(),
            })
        }
        // The page turn loop intercepts timer tasks before calling this
        // function so interval re-arming can reach the scheduler.
        PageTask::Timer { .. } => unreachable!("timer tasks are executed by the page turn loop"),
    }
}

/// The first HTML-namespace element named `local_name` under `root`, in tree
/// order.
fn first_html_element_named(dom: &Dom, root: NodeId, local_name: &str) -> Option<NodeId> {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(
            dom.node(node).map(Node::kind),
            Some(NodeKind::Element(element))
                if element.namespace == Namespace::Html && element.local_name == local_name
        ) {
            return Some(node);
        }
        if let Some(children) = dom.children(node) {
            stack.extend(children.iter().rev().copied());
        }
    }
    None
}

fn collect_text_content(dom: &Dom, root: NodeId, text: &mut String) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if let Some(NodeKind::Text(value)) = dom.node(node).map(Node::kind) {
            text.push_str(value);
        }
        if let Some(children) = dom.children(node) {
            stack.extend(children.iter().rev().copied());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DocumentScriptQueueError, Page, PageDomEvent, PageJob, PageLimits, PageOptions,
        PageQueueError, PageTask, PreparedPageScript, collect_text_content,
    };
    use crate::dom::{Dom, NodeId, NodeKind};
    use crate::event_loop::{EventLoopLimits, MicrotaskCheckpoint, RenderingDecision};
    use crate::js::{CompiledScript, DynamicModuleUnit, RuntimeLimits};
    use crate::script::{ScriptDiscoveryLimits, ScriptScheduling};
    use std::time::Duration;
    use url::Url;

    fn element_with_id(dom: &Dom, id: &str) -> NodeId {
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            if matches!(
                dom.node(node).map(crate::dom::Node::kind),
                Some(NodeKind::Element(_))
            ) && dom.attribute(node, "id").expect("element lookup succeeds") == Some(id)
            {
                return node;
            }
            pending.extend(dom.children(node).unwrap_or_default().iter().rev());
        }
        panic!("test element #{id} must exist");
    }

    #[test]
    fn real_video_wakes_native_pump_and_publishes_only_changed_frames() {
        let url = Url::parse("https://example.test/app").unwrap();
        let mut page = Page::with_url(
            "<!doctype html><video id=player src='silent.mp4'></video>",
            &url,
        );
        page.queue_script(
            "var v = document.getElementById('player'); var seen = []; \
             for (const name of ['timeupdate','seeking','seeked']) { \
               v.addEventListener(name, e => { seen.push(e.type + ':' + e.isTrusted + ':' + (e.target === v)); \
                 document.title = seen.join(','); }); } v.play();",
        )
        .unwrap();
        page.pump_until_idle_without_render(Duration::ZERO).unwrap();
        let requests = page.take_pending_fetch_requests();
        assert_eq!(requests.len(), 1);
        page.settle_fetch(
            requests[0].id,
            Ok(crate::js::FetchOutcome {
                status: 200,
                status_text: "OK".to_owned(),
                headers: Vec::new(),
                body: include_bytes!("../../render-js/tests/fixtures/progressive-avc-silent.mp4")
                    .to_vec(),
            }),
        )
        .unwrap();
        let node = element_with_id(page.document().dom(), "player");
        page.pump_until_idle_without_render(Duration::ZERO).unwrap();
        let (dirty, first) = page.publish_render_resources();
        assert!(dirty);
        let first = &first.get_for_node(node).unwrap().image;
        assert_eq!((first.width(), first.height()), (96, 64));
        assert!(!page.publish_canvas_changes());
        assert_eq!(page.next_wake_deadline(), Some(Duration::from_millis(33)));
        page.pump_until_idle_without_render(Duration::from_millis(500))
            .unwrap();
        let (dirty, later) = page.publish_render_resources();
        assert!(dirty);
        assert_ne!(
            first.pixels(),
            later.get_for_node(node).unwrap().image.pixels()
        );
        assert!(
            page.document_title()
                .unwrap_or_default()
                .contains("timeupdate:true:true"),
            "an otherwise idle presentation clock must deliver timeupdate"
        );
        page.queue_script("v.pause();").unwrap();
        page.pump_until_idle_without_render(Duration::from_millis(500))
            .unwrap();
        page.publish_canvas_changes();
        page.pump_until_idle_without_render(Duration::from_millis(900))
            .unwrap();
        assert!(!page.publish_canvas_changes());
        assert_eq!(page.next_wake_deadline(), None);
        page.queue_script("v.currentTime = 0.25;").unwrap();
        page.pump_until_idle_without_render(Duration::from_millis(900))
            .unwrap();
        // No unrelated input/timer is queued after the seek. The media task
        // must nevertheless execute and expose the original trusted target.
        page.pump_until_idle_without_render(Duration::from_millis(950))
            .unwrap();
        let events = page.document_title().unwrap_or_default();
        assert_eq!(events.matches("seeking:true:true").count(), 1, "{events}");
        assert_eq!(events.matches("seeked:true:true").count(), 1, "{events}");
        let seek_events = events.split("seeking:true:true").nth(1).unwrap();
        assert!(
            seek_events.contains("timeupdate:true:true,seeked:true:true"),
            "{events}"
        );
    }

    fn text_of(dom: &Dom, id: &str) -> String {
        let mut text = String::new();
        collect_text_content(dom, element_with_id(dom, id), &mut text);
        text
    }

    #[test]
    fn document_inline_scripts_share_one_realm_and_render_after_dom_mutation() {
        let mut page = Page::new(
            "<!doctype html><p id=message>before</p>\
             <script>var suffix = '-first'; document.getElementById('message').textContent = 'script' + suffix;</script>\
             <script>document.getElementById('message').setAttribute('data-order', suffix + '-second');</script>",
        );
        let initial_revision = page.snapshot().revision;
        let queue = page.queue_document_scripts(
            &Url::parse("https://example.test/page").expect("base URL"),
            ScriptDiscoveryLimits::default(),
        );

        assert_eq!(queue.queued.len(), 2);
        assert_eq!(queue.diagnostics, []);
        assert_eq!(queue.errors, []);

        let first = page
            .run_one_turn_reference()
            .expect("first invalidation succeeds")
            .expect("first script is queued");
        assert!(first.executions[0].result.is_ok());
        assert!(first.render.is_some());

        let second = page
            .run_one_turn_reference()
            .expect("second invalidation succeeds")
            .expect("second script is queued");
        assert!(second.executions[0].result.is_ok());
        assert!(second.render.is_some());

        let message = element_with_id(page.document().dom(), "message");
        assert_eq!(
            page.document().dom().attribute(message, "data-order"),
            Ok(Some("-first-second"))
        );
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "script-first"
        ));
        assert!(page.snapshot().revision > initial_revision);
    }

    #[test]
    fn focus_element_runs_the_focus_events_and_reports_the_transition() {
        let mut page = Page::new(
            "<!doctype html><input id=first><button id=second>b</button><p id=log></p>\
             <script>\
               window.order = [];\
               for (const id of ['first', 'second']) {\
                 const el = document.getElementById(id);\
                 for (const type of ['blur', 'focusout', 'focus', 'focusin']) {\
                   el.addEventListener(type, () => order.push(id + ':' + type));\
                 }\
               }\
             </script>",
        );
        let queue = page.queue_document_scripts(
            &Url::parse("https://example.test/page").expect("base URL"),
            ScriptDiscoveryLimits::default(),
        );
        assert_eq!(queue.queued.len(), 1);
        page.pump_until_idle_without_render(Duration::ZERO)
            .expect("listeners are installed");

        let first = element_with_id(page.document().dom(), "first");
        let second = element_with_id(page.document().dom(), "second");

        let gained = page
            .focus_element(first)
            .expect("focus listeners do not throw");
        assert_eq!(gained.previous, None);
        assert_eq!(gained.current, Some(first));

        let moved = page
            .focus_element(second)
            .expect("focus listeners do not throw");
        assert_eq!(moved.previous, Some(first));
        assert_eq!(moved.current, Some(second));

        let lost = page.blur_focused().expect("blur listeners do not throw");
        assert_eq!(lost.previous, Some(second));
        assert_eq!(lost.current, None);

        page.queue_script("document.getElementById('log').textContent = order.join(',')")
            .expect("the report fits the page limits");
        page.pump_until_idle_without_render(Duration::ZERO)
            .expect("the report script runs");
        let log = element_with_id(page.document().dom(), "log");
        let text = page.document().dom().children(log).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value
                == "first:focus,first:focusin,\
                    first:blur,first:focusout,second:focus,second:focusin,\
                    second:blur,second:focusout"
        ));
    }

    #[test]
    fn advance_focus_walks_the_sequential_order_and_wraps() {
        let mut page = Page::new(
            "<!doctype html><button id=one>1</button><button id=two>2</button>\
             <button id=three>3</button>",
        );
        let (one, two, three) = {
            let dom = page.document().dom();
            (
                element_with_id(dom, "one"),
                element_with_id(dom, "two"),
                element_with_id(dom, "three"),
            )
        };

        // With nothing focused, forward starts at the first element and
        // backward at the last.
        let first = page
            .advance_focus(crate::interaction::FocusNavigationDirection::Forward)
            .expect("no focus listeners throw");
        assert_eq!((first.previous, first.current), (None, Some(one)));
        let second = page
            .advance_focus(crate::interaction::FocusNavigationDirection::Forward)
            .expect("no focus listeners throw");
        assert_eq!((second.previous, second.current), (Some(one), Some(two)));
        let back = page
            .advance_focus(crate::interaction::FocusNavigationDirection::Backward)
            .expect("no focus listeners throw");
        assert_eq!((back.previous, back.current), (Some(two), Some(one)));
        let wrapped = page
            .advance_focus(crate::interaction::FocusNavigationDirection::Backward)
            .expect("no focus listeners throw");
        assert_eq!(
            (wrapped.previous, wrapped.current),
            (Some(one), Some(three))
        );
    }

    #[test]
    fn no_render_pump_advances_scripts_without_blocking_on_layout() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        let initial_snapshot_revision = page.snapshot().revision;
        page.queue_script("document.getElementById('message').textContent = 'after';")
            .expect("script fits the page limits");

        let outcome = page
            .pump_until_idle_without_render(Duration::ZERO)
            .expect("script task should execute without rendering");

        assert_eq!(outcome.executed_turns, 1);
        assert_eq!(outcome.rendered_turns, 0);
        assert_eq!(page.snapshot().revision, initial_snapshot_revision);
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "after"
        ));
    }

    #[test]
    fn bounded_pump_stops_at_watched_task_without_reordering_or_losing_work() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        let first = page.queue_script("1").unwrap();
        let watched = page.queue_script("2").unwrap();
        let last = page.queue_script("3").unwrap();
        let limited = page
            .pump_at_most_without_render_until_task(Duration::ZERO, 1, None, Some(watched))
            .unwrap();
        assert_eq!(limited.task_results[0].0, first);
        let stopped = page
            .pump_at_most_without_render_until_task(Duration::ZERO, 8, None, Some(watched))
            .unwrap();
        assert_eq!(stopped.executed_turns, 1);
        assert_eq!(stopped.task_results[0].0, watched);
        let remaining = page.pump_at_most_without_render(Duration::ZERO, 8).unwrap();
        assert_eq!(remaining.task_results[0].0, last);
    }

    #[test]
    fn queued_fetch_resumes_the_same_checkpoint_before_other_network_or_timer_tasks() {
        let url = Url::parse("https://example.test/").unwrap();
        let mut page = Page::with_url("<p id=log></p>", &url);
        page.queue_script(
            "const log = document.getElementById('log');
             fetch('/ok').then(function(response) {
                 log.textContent += response.status;
                 queueMicrotask(function() { log.textContent += 'M'; });
                 setTimeout(function() { log.textContent += 'T'; }, 0);
             });
             fetch('/err').catch(function() { log.textContent += 'E'; });",
        )
        .unwrap();
        page.run_one_turn_without_render().unwrap().unwrap();
        let requests = page.take_pending_fetch_requests();
        assert_eq!(requests.len(), 2);
        let first = page
            .queue_fetch_response(
                requests[0].id,
                Ok(crate::js::FetchOutcome {
                    status: 200,
                    status_text: "OK".into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                }),
            )
            .unwrap();
        let second = page
            .queue_fetch_response(requests[1].id, Err("offline".into()))
            .unwrap();
        assert_eq!(text_of(page.document().dom(), "log"), "");
        for expected in ["", "200"] {
            page.runtime_mut().collect_garbage();
            let slice = page
                .pump_at_most_without_render_until(
                    Duration::ZERO,
                    8,
                    Some(std::time::Instant::now()),
                )
                .unwrap();
            assert_eq!(slice.executed_turns, 0);
            assert!(page.has_suspended_checkpoint());
            assert_eq!(text_of(page.document().dom(), "log"), expected);
        }
        page.runtime_mut().collect_garbage();
        let complete = page.run_one_turn_without_render().unwrap().unwrap();
        assert_eq!(complete.event_loop.task.id, first);
        assert_eq!(
            complete.event_loop.task.source,
            crate::event_loop::TaskSource::Networking
        );
        assert_eq!(text_of(page.document().dom(), "log"), "200M");
        let rest = page
            .pump_until_idle_without_render(Duration::from_secs(1))
            .unwrap();
        assert_eq!(rest.task_results[0].0, second);
        assert_eq!(text_of(page.document().dom(), "log"), "200MET");
    }

    #[test]
    fn finalization_cleanup_from_idle_gc_wakes_page_as_a_future_task() {
        let mut page = Page::new("<p id=log></p>");
        page.queue_script("var target={}, registry=new FinalizationRegistry(held=>document.getElementById('log').textContent=held); registry.register(target,'done');target=null;").unwrap();
        page.run_one_turn_without_render().unwrap().unwrap();
        assert_eq!(text_of(page.document().dom(), "log"), "");
        page.runtime_mut().collect_garbage();
        assert!(page.has_pending_immediate_work());
        assert_eq!(page.next_wake_deadline(), Some(Duration::ZERO));
        assert_eq!(text_of(page.document().dom(), "log"), "");
        page.run_one_turn_without_render().unwrap().unwrap();
        assert_eq!(text_of(page.document().dom(), "log"), "done");
    }

    #[test]
    fn weak_ref_keep_alive_spans_suspended_checkpoint_but_not_next_turn() {
        let mut page = Page::new("<p id=log></p>");
        page.queue_script(
            "const log=document.getElementById('log');
             var ref=new WeakRef({answer:42});
             log.textContent='S';
             queueMicrotask(()=>{log.textContent+=ref.deref().answer;});
             queueMicrotask(()=>{log.textContent+=ref.deref().answer;});",
        )
        .unwrap();
        for expected in ["S", "S42"] {
            let slice = page
                .pump_at_most_without_render_until(
                    Duration::ZERO,
                    8,
                    Some(std::time::Instant::now()),
                )
                .unwrap();
            assert_eq!(slice.executed_turns, 0);
            assert!(page.has_suspended_checkpoint());
            assert_eq!(text_of(page.document().dom(), "log"), expected);
            page.runtime_mut().collect_garbage();
        }
        page.run_one_turn_without_render().unwrap().unwrap();
        assert_eq!(text_of(page.document().dom(), "log"), "S4242");
        page.runtime_mut().collect_garbage();
        page.queue_script("log.textContent+=String(ref.deref());")
            .unwrap();
        page.run_one_turn_without_render().unwrap().unwrap();
        assert_eq!(text_of(page.document().dom(), "log"), "S4242undefined");
    }

    #[test]
    fn checkpoint_yield_preserves_fifo_gc_and_timer_order() {
        let mut page = Page::new("<p id=log></p>");
        let first = page
            .queue_script(
                "const log = document.getElementById('log');
             log.textContent = 'S';
             queueMicrotask(function() {
                 log.textContent += 'A';
                 queueMicrotask(function() { log.textContent += 'C'; });
             });
             Promise.resolve().then(function() { log.textContent += 'B'; });
             setTimeout(function() { log.textContent += 'T'; }, 0);",
            )
            .unwrap();
        let second = page.queue_script("log.textContent += 'D';").unwrap();
        // An expired deadline deterministically permits one runnable per call.
        // A forced GC after every slice also covers the nested callback C.
        for expected in ["S", "SA", "SAB"] {
            let outcome = page
                .pump_at_most_without_render_until(
                    Duration::ZERO,
                    8,
                    Some(std::time::Instant::now()),
                )
                .unwrap();
            assert_eq!(outcome.executed_turns, 0);
            assert_eq!(
                outcome.task_results,
                [] as [(
                    crate::event_loop::TaskId,
                    Result<render_js::ScriptOutcome, render_js::JsError>
                ); 0]
            );
            assert!(page.has_suspended_checkpoint());
            assert!(page.has_pending_immediate_work());
            assert_eq!(text_of(page.document().dom(), "log"), expected);
            page.runtime_mut().collect_garbage();
        }
        let done = page
            .pump_at_most_without_render_until_task(Duration::from_secs(1), 8, None, Some(first))
            .unwrap();
        assert_eq!(done.executed_turns, 1);
        assert_eq!(done.task_results[0].0, first);
        assert!(!page.has_suspended_checkpoint());
        assert_eq!(text_of(page.document().dom(), "log"), "SABC");
        let rest = page
            .pump_until_idle_without_render(Duration::from_secs(1))
            .unwrap();
        assert_eq!(rest.task_results[0].0, second);
        assert_eq!(text_of(page.document().dom(), "log"), "SABCDT");
    }

    #[test]
    fn checkpoint_yield_keeps_cumulative_limits_source_bytes_and_render_cursor() {
        let mut page = Page::with_options(
            "<p id=log></p>",
            PageOptions {
                event_loop_limits: EventLoopLimits {
                    max_microtasks_per_checkpoint: 2,
                    ..EventLoopLimits::default()
                },
                ..PageOptions::default()
            },
        );
        let initial = page.snapshot().revision;
        let task = page
            .queue_script("const log = document.getElementById('log'); log.textContent = 'start';")
            .unwrap();
        let job = "log.textContent += '!';";
        for _ in 0..3 {
            page.queue_microtask(PageTask::script(job)).unwrap();
        }
        for pending in [3, 2] {
            let outcome = page
                .pump_at_most_without_render_until(
                    Duration::ZERO,
                    1,
                    Some(std::time::Instant::now()),
                )
                .unwrap();
            assert_eq!(outcome.executed_turns, 0);
            assert_eq!(page.snapshot().revision, initial);
            assert_eq!(page.queued_script_source_bytes(), pending * job.len());
        }
        // A regular unbounded turn resumes the checkpoint even with no ready task.
        let turn = page.run_one_turn_reference().unwrap().unwrap();
        assert_eq!(turn.event_loop.task.id, task);
        assert_eq!(turn.executions.len(), 3);
        assert_eq!(
            turn.event_loop.microtasks,
            MicrotaskCheckpoint::ResourceLimitReached {
                executed: 2,
                discarded: 1
            }
        );
        assert_eq!(turn.invalidation.from_revision, initial);
        assert_eq!(turn.render.unwrap().previous_revision, Some(initial));
        assert_eq!(page.queued_script_source_bytes(), 0);
        assert_eq!(text_of(page.document().dom(), "log"), "start!!");
        assert!(!page.has_pending_work());
        assert!(!page.has_suspended_checkpoint());
    }

    #[test]
    fn document_script_queue_reports_external_work_atomically() {
        let mut page = Page::new(
            "<!doctype html>\
             <script>document.title = 'must-not-run-ahead';</script>\
             <script type=module>ignored()</script>\
             <script src=/app.js></script>\
             <script>document.title = 'also-blocked';</script>\
             <script async>ignored()</script>",
        );
        let queue = page.queue_document_scripts(
            &Url::parse("https://example.test/path/").expect("base URL"),
            ScriptDiscoveryLimits::default(),
        );

        assert_eq!(queue.queued, []);
        assert_eq!(page.event_loop().pending_task_count(), 0);
        assert_eq!(queue.diagnostics, []);
        assert!(matches!(
            queue.errors.as_slice(),
            [DocumentScriptQueueError::ExternalScriptPending { resolved_url, .. }]
                if resolved_url.as_str() == "https://example.test/app.js"
        ));
    }

    #[test]
    fn document_script_queue_runs_inline_modules_in_deferred_order() {
        let mut page = Page::new(
            "<!doctype html><p id=message>before</p>\
             <script>var order = 'classic';</script>\
             <script type=module>order += '-module';</script>\
             <script nomodule>order += '-legacy';</script>\
             <script defer>order += '-defer';</script>\
             <script defer>document.getElementById('message').setAttribute('data-order', order);</script>",
        );
        let queue = page.queue_document_scripts(
            &Url::parse("https://example.test/path/").expect("base URL"),
            ScriptDiscoveryLimits::default(),
        );

        assert_eq!(queue.queued.len(), 4);
        assert_eq!(queue.diagnostics, []);
        assert_eq!(queue.errors, []);

        while page
            .run_one_turn_reference()
            .expect("inline script turn renders")
            .is_some()
        {}

        let message = element_with_id(page.document().dom(), "message");
        assert_eq!(
            page.document().dom().attribute(message, "data-order"),
            Ok(Some("classic-defer"))
        );

        page.queue_script("document.getElementById('message').setAttribute('data-order', order);")
            .expect("post-module assertion fits the page limits");
        page.run_one_turn_reference()
            .expect("post-module assertion renders")
            .expect("post-module assertion is queued");
        assert_eq!(
            page.document().dom().attribute(message, "data-order"),
            Ok(Some("classic-defer-module"))
        );
    }

    #[test]
    fn inline_module_scripts_keep_their_declarations_and_scope() {
        let mut page = Page::new(
            "<!doctype html><p id=message>before</p>\
             <script type=module>\
               export const label = 'mod'; export function twice(n) { return n * 2; }\
               const hidden = twice(21);\
               document.getElementById('message').setAttribute('data-out', label + hidden + typeof globalThis.hidden);\
             </script>",
        );
        let queue = page.queue_document_scripts(
            &Url::parse("https://example.test/page").expect("base URL"),
            ScriptDiscoveryLimits::default(),
        );
        assert!(queue.errors.is_empty(), "{:?}", queue.errors);
        let turn = page
            .run_one_turn_reference()
            .expect("turn renders")
            .expect("module task is queued");
        assert!(
            turn.executions[0].result.is_ok(),
            "{:?}",
            turn.executions[0].result
        );
        let message = element_with_id(page.document().dom(), "message");
        assert_eq!(
            page.document().dom().attribute(message, "data-out"),
            Ok(Some("mod42undefined"))
        );
    }

    #[test]
    fn inline_module_with_imports_is_reported_not_run_half_linked() {
        let mut page = Page::new(
            "<!doctype html><script type=module>import { a } from './a.js'; var ran = 1;</script>",
        );
        let queue = page.queue_document_scripts(
            &Url::parse("https://example.test/page").expect("base URL"),
            ScriptDiscoveryLimits::default(),
        );
        assert_eq!(queue.queued, []);
        assert!(matches!(
            queue.errors.as_slice(),
            [DocumentScriptQueueError::Module { message, .. }] if message.contains("a.js")
        ));
    }

    #[test]
    fn prepared_module_graph_links_across_modules_in_the_page_realm() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        let revision = page.document().dom().revision();
        let owner = element_with_id(page.document().dom(), "message");
        let limits = RuntimeLimits::default();
        let base = Url::parse("https://example.test/index.html").expect("base");
        let mut graph = crate::module_graph::ModuleGraph::new();
        let entry_source = "import { greet } from './lib.js'; \
             document.getElementById('message').setAttribute('data-out', greet('page'));";
        let entry =
            crate::js::CompiledScript::compile_module(entry_source, &limits).expect("entry");
        graph.add("entry", base, entry.clone());
        let pending = graph.take_pending();
        graph.complete(
            &pending[0],
            Ok((
                pending[0].clone(),
                "export const greet = (who) => 'hello ' + who;".to_owned(),
            )),
            &limits,
        );
        assert_eq!(graph.take_pending(), []);
        let queue = page.queue_prepared_scripts(
            revision,
            vec![PreparedPageScript {
                owner,
                source_order: 0,
                scheduling: ScriptScheduling::Defer,
                compiled: entry,
                module: graph.entry("entry"),
            }],
        );
        assert_eq!(queue.errors, []);
        let turn = page
            .run_one_turn_reference()
            .expect("turn renders")
            .expect("module task");
        assert!(
            turn.executions[0].result.is_ok(),
            "{:?}",
            turn.executions[0].result
        );
        assert_eq!(
            page.document().dom().attribute(owner, "data-out"),
            Ok(Some("hello page"))
        );
    }

    #[test]
    fn compiled_script_task_executes_without_reparsing_in_the_page_realm() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        let script = crate::js::CompiledScript::compile(
            "document.getElementById('message').textContent = 'compiled';",
            &RuntimeLimits::default(),
        )
        .expect("script compiles before queuing");
        page.queue_compiled_script(script, None)
            .expect("compiled task fits scheduler");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("compiled task is ready");

        assert!(turn.executions[0].result.is_ok());
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "compiled"
        ));
    }

    #[test]
    fn prepared_script_batch_preserves_browser_scheduling_groups() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        let revision = page.document().dom().revision();
        let limits = RuntimeLimits::default();
        let compile = |source| {
            crate::js::CompiledScript::compile(source, &limits).expect("prepared script compiles")
        };
        let owner = element_with_id(page.document().dom(), "message");
        let queue = page.queue_prepared_scripts(
            revision,
            vec![
                PreparedPageScript {
                    owner,
                    source_order: 3,
                    scheduling: ScriptScheduling::Defer,
                    compiled: compile("order += 'D3';"),
                    module: None,
                },
                PreparedPageScript {
                    owner,
                    source_order: 0,
                    scheduling: ScriptScheduling::ParserBlocking,
                    compiled: compile("var order = 'P0';"),
                    module: None,
                },
                PreparedPageScript {
                    owner,
                    source_order: 4,
                    scheduling: ScriptScheduling::Async,
                    compiled: compile("order += 'A4';"),
                    module: None,
                },
                PreparedPageScript {
                    owner,
                    source_order: 1,
                    scheduling: ScriptScheduling::Defer,
                    compiled: compile("order += 'D1';"),
                    module: None,
                },
                PreparedPageScript {
                    owner,
                    source_order: 2,
                    scheduling: ScriptScheduling::Async,
                    compiled: compile("order += 'A2';"),
                    module: None,
                },
            ],
        );
        assert_eq!(queue.queued.len(), 5);
        assert_eq!(queue.errors, []);
        page.queue_script("document.getElementById('message').setAttribute('data-order', order);")
            .expect("observer script fits");

        while page
            .run_one_turn_reference()
            .expect("prepared script turn renders")
            .is_some()
        {}

        assert_eq!(
            page.document().dom().attribute(owner, "data-order"),
            Ok(Some("P0A4A2D1D3"))
        );
    }

    #[test]
    fn prepared_script_batch_rejects_a_stale_dom_revision_atomically() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        let stale_revision = page.document().dom().revision();
        let owner = element_with_id(page.document().dom(), "message");
        page.document
            .dom_mut()
            .set_attribute(owner, "data-mutated", "true")
            .expect("test mutation succeeds");
        let script = crate::js::CompiledScript::compile(
            "document.getElementById('message').textContent = 'must not run';",
            &RuntimeLimits::default(),
        )
        .expect("prepared script compiles");

        let queue = page.queue_prepared_scripts(
            stale_revision,
            vec![PreparedPageScript {
                owner,
                source_order: 0,
                scheduling: ScriptScheduling::ParserBlocking,
                compiled: script,
                module: None,
            }],
        );

        assert_eq!(queue.queued, []);
        assert_eq!(page.event_loop().pending_task_count(), 0);
        assert!(matches!(
            queue.errors.as_slice(),
            [DocumentScriptQueueError::StaleDiscovery { .. }]
        ));
    }

    #[test]
    fn script_turn_mutates_one_dom_and_produces_plan_snapshot_and_dirty_diff() {
        let mut page = Page::new(
            "<!doctype html><style>p { display:block; width:160px }</style>\
             <p id=message>before</p>",
        );
        let target_before = element_with_id(page.document().dom(), "message");
        let initial_revision = page.snapshot().revision;
        page.queue_script(
            r#"
                const target = document.getElementById("message");
                target.textContent = "updated";
                target.setAttribute("data-state", "live");
                const badge = document.createElement("span");
                badge.setAttribute("id", "badge");
                badge.textContent = "!";
                target.appendChild(badge);
            "#,
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation lineage remains valid")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 1);
        assert!(turn.executions[0].result.is_ok());
        assert!(matches!(turn.executions[0].job, PageJob::Task { .. }));
        assert!(matches!(
            turn.event_loop.rendering.decision,
            RenderingDecision::Incremental(_)
        ));
        assert_eq!(turn.invalidation.from_revision, initial_revision);
        assert_eq!(
            turn.invalidation.to_revision,
            page.document().dom().revision()
        );
        assert!(turn.invalidation.style.is_required());
        assert!(turn.invalidation.layout.is_required());
        assert!(turn.invalidation.paint.is_required());

        let target_after = element_with_id(page.document().dom(), "message");
        assert_eq!(target_after, target_before);
        assert_eq!(
            page.document().dom().attribute(target_after, "data-state"),
            Ok(Some("live"))
        );
        let badge = element_with_id(page.document().dom(), "badge");
        assert_eq!(page.document().dom().parent(badge), Some(target_after));

        let update = turn.render.expect("DOM mutations require rendering");
        assert_eq!(update.previous_revision, Some(initial_revision));
        assert_eq!(update.revision, page.snapshot().revision);
        let diff = update
            .display_list_diff
            .expect("previous snapshot yields a diff");
        assert_eq!(diff.from_revision, initial_revision);
        assert_eq!(diff.to_revision, page.snapshot().revision);
        assert!(!diff.inserted.is_empty() || !diff.changed.is_empty());
        assert_ne!(diff.dirty_rects, []);
        assert_eq!(page.queued_script_source_bytes(), 0);
    }

    #[test]
    fn slotchange_fires_when_a_slots_assigned_nodes_change() {
        let mut page =
            Page::new("<!doctype html><div id=host><span id=light>L</span></div><p id=log></p>");
        page.queue_script(
            "const host = document.getElementById('host'); \
             const root = host.attachShadow({ mode: 'open' }); \
             const slot = document.createElement('slot'); \
             root.appendChild(slot); \
             const log = document.getElementById('log'); \
             let count = 0; \
             slot.addEventListener('slotchange', () => { \
               count += 1; \
               log.textContent = count + ':' + slot.assignedNodes().length; \
             });",
        )
        .expect("slot setup task fits");
        let turn = page
            .run_one_turn_reference()
            .expect("turn runs")
            .expect("a turn ran");
        assert!(
            turn.executions
                .iter()
                .any(|execution| matches!(execution.job, PageJob::SlotChange { .. })),
            "attaching the shadow and slot must signal the initial assignment: {:?}",
            turn.executions
        );
        assert_eq!(text_of(page.document().dom(), "log"), "1:1");

        page.queue_script("document.getElementById('light').remove();")
            .expect("removal task fits");
        let turn = page
            .run_one_turn_reference()
            .expect("turn runs")
            .expect("a turn ran");
        assert!(
            turn.executions
                .iter()
                .any(|execution| matches!(execution.job, PageJob::SlotChange { .. })),
            "removing the only slottable must signal another change: {:?}",
            turn.executions
        );
        assert_eq!(text_of(page.document().dom(), "log"), "2:0");
    }

    #[test]
    fn typed_microtask_runs_after_task_in_the_same_rendering_turn() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "const target = document.getElementById('message'); target.textContent = 'task';",
        )
        .expect("task fits");
        page.queue_microtask(PageTask::script("target.textContent = 'microtask';"))
            .expect("microtask fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("task is ready");

        assert_eq!(turn.executions.len(), 2);
        assert!(matches!(turn.executions[0].job, PageJob::Task { .. }));
        assert!(matches!(turn.executions[1].job, PageJob::Microtask { .. }));
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page
            .document()
            .dom()
            .children(message)
            .expect("message children")[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "microtask"
        ));
    }

    #[test]
    fn script_queue_microtask_runs_before_the_same_turns_rendering_opportunity() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "function update() { const target = document.getElementById('message'); target.textContent = 'microtask'; } queueMicrotask(update);",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 2);
        assert!(matches!(turn.executions[0].job, PageJob::Task { .. }));
        assert!(matches!(turn.executions[1].job, PageJob::Microtask { .. }));
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        assert!(matches!(
            turn.event_loop.microtasks,
            MicrotaskCheckpoint::Complete { executed: 1 }
        ));
        assert!(turn.invalidation.layout.is_required());
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "microtask"
        ));
    }

    #[test]
    fn promise_reactions_run_in_registration_order_before_rendering() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "const target = document.getElementById('message'); let order = ''; Promise.resolve('A').then(function(value) { order = order + value; target.textContent = order; return 'B'; }).then(function(value) { order = order + value; target.textContent = order; }); order = order + 'S';",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 3);
        assert!(matches!(turn.executions[0].job, PageJob::Task { .. }));
        assert!(
            turn.executions[1..]
                .iter()
                .all(|execution| matches!(execution.job, PageJob::Microtask { .. }))
        );
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        assert!(matches!(
            turn.event_loop.microtasks,
            MicrotaskCheckpoint::Complete { executed: 2 }
        ));
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "SAB"
        ));
    }

    #[test]
    fn promise_rejection_is_recovered_by_catch_before_rendering() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "const target = document.getElementById('message'); Promise.reject('failure').catch(function(reason) { target.textContent = 'caught-' + reason; });",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 2, "{:#?}", turn.executions);
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "caught-failure"
        ));
    }

    #[test]
    fn queue_microtask_and_promise_reactions_share_fifo_ordering() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "const target = document.getElementById('message'); let order = ''; queueMicrotask(function() { order = order + 'Q'; target.textContent = order; }); Promise.resolve().then(function() { order = order + 'P'; target.textContent = order; });",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 3);
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "QP"
        ));
    }

    #[test]
    fn a_microtask_callback_survives_collections_while_an_earlier_one_runs() {
        // Microtasks waiting in the page event loop are reachable only from
        // that loop. The runtime must be told about them, or a collection
        // inside the first callback sweeps the second one's bound callable and
        // the second task fails as "not callable".
        let options = PageOptions {
            runtime_limits: RuntimeLimits {
                max_heap_objects: 4_096,
                ..RuntimeLimits::default()
            },
            ..PageOptions::default()
        };
        let mut page = Page::with_options("<!doctype html><p id=message>before</p>", options);
        page.queue_script(
            "const target = document.getElementById('message');
             queueMicrotask(function () {
                 for (var i = 0; i < 8000; i++) { var junk = { i: i, pad: [i] }; }
             });
             queueMicrotask(function () { target.textContent = 'second-ran'; });",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "second-ran"
        ));
    }

    #[test]
    fn thrown_reaction_rejects_the_chained_promise() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "const target = document.getElementById('message'); Promise.resolve().then(function() { throw 'reaction-failed'; }).catch(function(reason) { target.textContent = reason; });",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 3);
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "reaction-failed"
        ));
    }

    #[test]
    fn promise_chain_adopts_a_returned_promise() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "const target = document.getElementById('message'); Promise.resolve('outer').then(function() { return Promise.resolve('inner'); }).then(function(value) { target.textContent = value; });",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        // The script task, then four jobs: the first reaction returns a promise, so
        // NewPromiseResolveThenableJob (27.2.2.2) runs, which registers a reaction on
        // the inner promise (27.2.5.4.1 PerformPromiseThen); that reaction resolves the
        // derived promise, and the final `then` runs as the last reaction job.
        assert_eq!(turn.executions.len(), 5);
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "inner"
        ));
    }

    #[test]
    fn promise_constructor_resolve_adopts_another_promise() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "const target = document.getElementById('message'); const inner = Promise.resolve('adopted'); const outer = new Promise(function(resolve) { resolve(inner); }); outer.then(function(value) { target.textContent = value; });",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        // The script task, then the NewPromiseResolveThenableJob (27.2.2.2) for the
        // resolution with a promise, its reaction on the inner promise, and the
        // reaction that settles the outer promise.
        assert_eq!(turn.executions.len(), 4);
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "adopted"
        ));
    }

    #[test]
    fn promise_constructor_executor_settles_only_once() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "const target = document.getElementById('message'); const promise = new Promise(function(resolve, reject) { resolve('first'); reject('second'); }); promise.then(function(value) { target.textContent = value; });",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 2);
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "first"
        ));
    }

    #[test]
    fn each_javascript_microtask_gets_a_fresh_execution_budget() {
        let options = PageOptions {
            runtime_limits: RuntimeLimits {
                max_execution_steps: 200,
                ..RuntimeLimits::default()
            },
            ..PageOptions::default()
        };
        let mut page = Page::with_options("<!doctype html><p id=message>before</p>", options);
        page.queue_script(
            "let i = 0; while (i < 10) { i = i + 1; } queueMicrotask(function() { let j = 0; while (j < 10) { j = j + 1; } document.getElementById('message').textContent = 'fresh-budget'; });",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 2, "{:#?}", turn.executions);
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok()),
            "{:#?}",
            turn.executions
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "fresh-budget"
        ));
    }

    #[test]
    fn queued_closure_retains_its_shared_environment_until_the_checkpoint() {
        let mut page = Page::new("<!doctype html><p id=message>before</p>");
        page.queue_script(
            "function schedule() { let prefix = 'closed-'; function update() { const target = document.getElementById('message'); target.textContent = prefix + 'over'; } queueMicrotask(update); prefix = 'carried-'; } schedule();",
        )
        .expect("script task fits");

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("script task is ready");

        assert_eq!(turn.executions.len(), 2);
        assert!(
            turn.executions
                .iter()
                .all(|execution| execution.result.is_ok())
        );
        let message = element_with_id(page.document().dom(), "message");
        let text = page.document().dom().children(message).unwrap()[0];
        assert!(matches!(
            page.document().dom().node(text).map(crate::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "carried-over"
        ));
    }

    #[test]
    fn page_source_limits_and_discarded_microtasks_keep_accounting_bounded() {
        let options = PageOptions {
            page_limits: PageLimits {
                max_queued_script_bytes: 8,
            },
            runtime_limits: RuntimeLimits {
                max_source_bytes: 6,
                ..RuntimeLimits::default()
            },
            event_loop_limits: EventLoopLimits {
                max_microtasks_per_checkpoint: 0,
                ..EventLoopLimits::default()
            },
            ..PageOptions::default()
        };
        let mut page = Page::with_options("<!doctype html><p>page</p>", options);

        assert!(matches!(
            page.queue_script("1234567"),
            Err(PageQueueError::ScriptSourceLimit { .. })
        ));
        page.queue_script("").expect("empty task fits");
        page.queue_microtask(PageTask::script("123456"))
            .expect("bounded microtask fits");
        assert!(matches!(
            page.queue_microtask(PageTask::script("abc")),
            Err(PageQueueError::QueuedSourceBytesLimit { .. })
        ));
        assert_eq!(page.queued_script_source_bytes(), 6);

        let turn = page
            .run_one_turn_reference()
            .expect("invalidation succeeds")
            .expect("empty script task is ready");
        assert!(matches!(
            turn.event_loop.microtasks,
            MicrotaskCheckpoint::ResourceLimitReached {
                executed: 0,
                discarded: 1
            }
        ));
        assert_eq!(page.queued_script_source_bytes(), 0);
    }

    #[test]
    fn document_title_reads_the_first_title_element() {
        let page = Page::new(
            "<!doctype html><html><head><title>百度一下，你就知道</title></head><body></body></html>",
        );
        assert_eq!(page.document_title(), Some("百度一下，你就知道".to_owned()));
    }

    #[test]
    fn document_title_is_none_without_a_usable_title_element() {
        let page = Page::new("<!doctype html><html><body><p>no title</p></body></html>");
        assert_eq!(page.document_title(), None);
        let blank = Page::new("<!doctype html><html><head><title>   </title></head></html>");
        assert_eq!(blank.document_title(), None);
    }

    #[test]
    fn script_title_assignment_reaches_the_document() {
        let mut page = Page::new(
            "<!doctype html><html><head><title>Static</title></head>\
             <body><script>document.title = 'Script Title';</script></body></html>",
        );
        let queue = page.queue_document_scripts(
            &Url::parse("https://example.test/page").expect("base URL"),
            ScriptDiscoveryLimits::default(),
        );
        assert_eq!(queue.queued.len(), 1);
        page.run_one_turn_reference()
            .expect("inline script turn succeeds")
            .expect("inline script is queued");
        assert_eq!(page.document_title(), Some("Script Title".to_owned()));
    }

    #[test]
    fn transitionend_carries_the_property_and_elapsed_time() {
        let mut page = Page::new("<!doctype html><html><body><div id='box'></div></body></html>");
        let target = element_with_id(page.document().dom(), "box");
        page.queue_script(
            "document.getElementById('box').addEventListener('transitionend', function (event) {
                 document.title = event.propertyName + ':' + event.elapsedTime + ':' + event.bubbles;
             });",
        )
        .expect("listener script queues");
        page.pump_until_idle_reference(Duration::ZERO)
            .expect("listener installs");
        let mut event = PageDomEvent::new(target, "transitionend").bubbles(true);
        event.properties.push((
            "propertyName".to_owned(),
            crate::js::JsValue::String("width".into()),
        ));
        event
            .properties
            .push(("elapsedTime".to_owned(), crate::js::JsValue::Number(1.0)));
        page.queue_dom_event(event).expect("transitionend queues");
        page.pump_until_idle_reference(Duration::ZERO)
            .expect("transitionend dispatches");
        assert_eq!(page.document_title(), Some("width:1:true".to_owned()));
    }

    #[test]
    fn transitioncancel_reaches_a_listener_with_its_properties() {
        let mut page = Page::new("<!doctype html><html><body><div id='box'></div></body></html>");
        let target = element_with_id(page.document().dom(), "box");
        page.queue_script(
            "document.getElementById('box').addEventListener('transitioncancel', function (event) {
                 document.title = 'cancel:' + event.propertyName + ':' + event.elapsedTime + ':' + event.bubbles;
             });",
        )
        .expect("listener script queues");
        page.pump_until_idle_reference(Duration::ZERO)
            .expect("listener installs");
        let mut event = PageDomEvent::new(target, "transitioncancel").bubbles(true);
        event.properties.push((
            "propertyName".to_owned(),
            crate::js::JsValue::String("width".into()),
        ));
        event
            .properties
            .push(("elapsedTime".to_owned(), crate::js::JsValue::Number(0.25)));
        page.queue_dom_event(event)
            .expect("transitioncancel queues");
        page.pump_until_idle_reference(Duration::ZERO)
            .expect("transitioncancel dispatches");
        assert_eq!(
            page.document_title(),
            Some("cancel:width:0.25:true".to_owned())
        );
    }

    #[test]
    fn transition_run_and_start_map_to_their_dom_event_types() {
        let node = NodeId::from_u64(77);
        for (kind, expected) in [
            (
                crate::css::transition::TransitionEventKind::Run,
                "transitionrun",
            ),
            (
                crate::css::transition::TransitionEventKind::Start,
                "transitionstart",
            ),
        ] {
            let event = PageDomEvent::from_transition(&crate::css::transition::TransitionEvent {
                kind,
                node,
                property: "width".to_owned(),
                elapsed_time: 0.25,
            });
            assert_eq!(event.event_type, expected);
            assert!(event.bubbles);
            assert!(
                event
                    .properties
                    .iter()
                    .any(|(name, value)| name == "elapsedTime"
                        && matches!(value, crate::js::JsValue::Number(number) if (*number - 0.25).abs() < 1.0e-6))
            );
        }
    }

    #[test]
    fn transitioncancel_reaches_a_detached_element_listener() {
        let mut page = Page::new("<!doctype html><html><body><div id='box'></div></body></html>");
        let target = element_with_id(page.document().dom(), "box");
        page.queue_script(
            "document.getElementById('box').addEventListener('transitioncancel', function (event) {
                 document.title = 'detached:' + event.propertyName + ':' + event.elapsedTime;
             });",
        )
        .expect("listener script queues");
        page.pump_until_idle_reference(Duration::ZERO)
            .expect("listener installs");
        let parent = page
            .document()
            .dom()
            .parent(target)
            .expect("target has a parent");
        page.document_mut()
            .dom_mut()
            .remove_child(parent, target)
            .expect("target detaches");
        let event = crate::css::transition::TransitionEvent {
            kind: crate::css::transition::TransitionEventKind::Cancel,
            node: target,
            property: "width".to_owned(),
            elapsed_time: 0.25,
        };
        page.queue_dom_event(PageDomEvent::from_transition(&event))
            .expect("cancel queues");
        page.pump_until_idle_reference(Duration::ZERO)
            .expect("detached cancel dispatches");
        assert_eq!(
            page.document_title(),
            Some("detached:width:0.25".to_owned())
        );
    }

    #[test]
    fn native_mse_level_52_admission_matches_actual_bounded_uhd_initialization() {
        const INIT: &[u8] =
            include_bytes!("../../render-js/tests/fixtures/fragmented-avc-uhd60-init.mp4");
        for native in [false, true] {
            let mut page =
                Page::new("<!doctype html><html><body><video id='v'></video></body></html>");
            page.runtime_mut().set_native_background_mse(native);
            page.queue_script(format!("var bytes = new Uint8Array({INIT:?});"))
                .unwrap();
            page.queue_script(r#"
                var v=document.getElementById('v'), m=new MediaSource(), b;
                var mime='video/mp4; codecs="avc1.640034"';
                var higher='video/mp4; codecs="avc1.640035"';
                var trace=[];
                function log(s){trace.push(s);document.title=trace.join('|')}
                log('mime:'+MediaSource.isTypeSupported(mime)+':'+MediaSource.isTypeSupported(higher));
                m.addEventListener('sourceopen',function(){
                    try{m.addSourceBuffer(higher);log('higherAccepted')}catch(e){log('higher:'+e.name)}
                    try{
                        b=m.addSourceBuffer(mime); log('accepted');
                        b.addEventListener('updateend',function(){log('init:'+v.videoWidth+'x'+v.videoHeight)});
                        b.appendBuffer(bytes);
                    }catch(e){log('rejected:'+e.name)}
                });
                v.src=URL.createObjectURL(m);
            "#).unwrap();
            let outcome = page.pump_until_idle_without_render(Duration::ZERO).unwrap();
            for (_, result) in outcome.task_results {
                assert!(result.is_ok(), "{result:?}");
            }
            let trace = page.document_title().unwrap_or_default();
            if native {
                assert_eq!(
                    trace,
                    "mime:true:false|higher:NotSupportedError|accepted|init:3840x2160"
                );
            } else {
                assert_eq!(
                    trace,
                    "mime:false:false|higher:NotSupportedError|rejected:NotSupportedError"
                );
            }
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "One deterministic end-to-end media clock and event regression"
    )]
    fn real_mse_append_tasks_stall_resume_and_publish_actual_video_pixels() {
        const BYTES: &[u8] =
            include_bytes!("../../render-js/tests/fixtures/fragmented-avc-silent.mp4");
        let mut page = Page::new("<!doctype html><html><body><video id='v'></video></body></html>");
        let fixture = format!("var bytes = new Uint8Array({BYTES:?});");
        page.queue_script(fixture).unwrap();
        page.queue_script(r#"
            var v = document.getElementById('v'), m = new MediaSource(), b;
            var trace = [], played = false, ended = false, stalled = false, resumed = false;
            function log(text) { trace.push(text); document.title = trace.join('|'); }
            v.addEventListener('waiting', function(e) { if(e.isTrusted && e.target === v) stalled = true; log('waiting'); });
            v.addEventListener('playing', function(e) { if(e.isTrusted && e.target === v) resumed = true; log('playing'); });
            v.addEventListener('ended', function(e) { ended = e.isTrusted && e.target === v; log('ended'); });
            var url = URL.createObjectURL(m);
            m.addEventListener('sourceopen', function(e) {
                log('open:' + e.isTrusted + ':' + (e.target===m));
                b = m.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
                log('list:' + m.sourceBuffers.length + ':' + (m.sourceBuffers[0]===b) + ':' + m.activeSourceBuffers.length);
                b.addEventListener('updatestart', function(e) { log('start:' + b.updating+':'+e.isTrusted+':'+(e.target===b)); });
                b.addEventListener('update', function(e) { log('update:' + b.updating+':'+e.isTrusted); });
                b.addEventListener('updateend', function(e) { log('end:' + b.updating+':'+e.isTrusted); });
                m.addEventListener('sourceended', function(e) { log('sourceended:' + e.isTrusted); });
                URL.revokeObjectURL(url);
                v.play().then(function() { played = true; log('fulfilled'); });
                b.appendBuffer(bytes.subarray(0,777));
                log('queued:' + b.updating + ':' + b.buffered.length + ':' + played);
                try { b.appendBuffer(bytes.subarray(0,1)); } catch(e) { log('duplicate:'+e.name); }
                Promise.resolve().then(function() { log('micro:' + b.updating); });
            });
            v.src = url;
            log('initial:'+m.readyState+':'+MediaSource.isTypeSupported('video/mp4; codecs="avc1.64001f"')+':'+MediaSource.isTypeSupported('audio/mp4'));
        "#).unwrap();
        let pump = |page: &mut Page, millis: u64| {
            let outcome = page
                .pump_until_idle_without_render(Duration::from_millis(millis))
                .unwrap();
            for (_, result) in outcome.task_results {
                assert!(result.is_ok(), "{result:?}");
            }
        };
        pump(&mut page, 0);
        let trace = page.document_title().unwrap_or_default();
        assert!(
            trace.contains("initial:closed:true:false|open:true:true|list:1:true:0"),
            "{trace}"
        );
        assert!(
            trace.contains("queued:true:0:false|duplicate:InvalidStateError|micro:true"),
            "{trace}"
        );
        assert!(
            trace.contains("start:true:true:true|update:false:true|end:false:true"),
            "{trace}"
        );
        assert!(!trace.contains("fulfilled"), "{trace}");
        assert_eq!(
            page.take_pending_fetch_requests(),
            [] as [render_js::PendingFetch; 0]
        );
        assert_eq!(
            page.video_frames.video_frame_nodes(),
            [] as [render_dom::NodeId; 0]
        );
        // GC with only the page's URL/attachment and pending media tasks owning
        // the source must preserve the actual source and original video.
        page.runtime_mut().collect_garbage();
        page.queue_script(
            r"
            var fragment = bytes.slice(777,9682);
            b.appendBuffer(fragment);
            fragment[0] = 255;
            log('firstQueued:' + b.updating + ':' + b.buffered.length);
        ",
        )
        .unwrap();
        pump(&mut page, 50);
        pump(&mut page, 100);
        page.queue_script("log('range:' + b.buffered.start(0) + ':' + b.buffered.end(0) + ':' + v.buffered.end(0)+':' + m.activeSourceBuffers.length + ':' + played);").unwrap();
        pump(&mut page, 150);
        let trace = page.document_title().unwrap_or_default();
        assert!(trace.contains("firstQueued:true:0"), "{trace}");
        assert!(trace.contains("range:0:2:2:1:true"), "{trace}");
        assert!(
            trace.find("playing").unwrap() < trace.find("fulfilled").unwrap(),
            "{trace}"
        );
        let node = element_with_id(page.document().dom(), "v");
        let first = page
            .video_frames
            .get_for_node(node)
            .expect("actual decoded frame is published")
            .id;
        for millis in (250..=3500).step_by(250) {
            pump(&mut page, millis);
        }
        page.queue_script("var stoppedAt = v.currentTime; log('stalled:' + (stoppedAt>0 && stoppedAt<2) + ':' + (!v.ended));").unwrap();
        pump(&mut page, 3600);
        page.queue_script("log('still:' + (v.currentTime===stoppedAt));")
            .unwrap();
        pump(&mut page, 4200);
        let trace = page.document_title().unwrap_or_default();
        assert!(trace.contains("stalled:true:true|still:true"), "{trace}");
        assert_ne!(page.video_frames.get_for_node(node).unwrap().id, first);
        page.queue_script("b.appendBuffer(bytes.subarray(9682)); log('secondQueued:'+b.updating+':'+b.buffered.end(0));").unwrap();
        pump(&mut page, 4300);
        page.queue_script("log('finalRange:'+b.buffered.end(0)+':'+m.readyState); m.endOfStream(); log('eos:'+m.readyState+':'+m.duration);").unwrap();
        pump(&mut page, 4400);
        for millis in (4500..=9000).step_by(250) {
            pump(&mut page, millis);
        }
        page.queue_script("log('final:'+ended+':'+v.currentTime+':'+stalled+':'+resumed);")
            .unwrap();
        pump(&mut page, 9100);
        let trace = page.document_title().unwrap_or_default();
        assert!(trace.contains("secondQueued:true:2"), "{trace}");
        assert!(trace.contains("finalRange:4:open|eos:ended:4"), "{trace}");
        assert!(trace.contains("sourceended:true"), "{trace}");
        assert!(trace.contains("final:true:4:true:true"), "{trace}");
        assert_eq!(
            page.take_pending_fetch_requests(),
            [] as [render_js::PendingFetch; 0]
        );
        page.queue_script("v.src='';").unwrap();
        pump(&mut page, 9200);
        assert_eq!(
            page.video_frames.video_frame_nodes(),
            [] as [render_dom::NodeId; 0]
        );
        page.queue_script("log('closed:'+m.readyState+':'+m.sourceBuffers.length);")
            .unwrap();
        pump(&mut page, 9300);
        assert!(
            page.document_title()
                .unwrap_or_default()
                .contains("closed:closed:0")
        );
    }

    #[test]
    fn mse_append_error_and_source_switch_do_not_publish_stale_data() {
        let mut page = Page::new("<!doctype html><html><body><video id='v'></video></body></html>");
        page.queue_script(r"
            var v=document.getElementById('v'), m=new MediaSource(), trace=[], b;
            function log(s) { trace.push(s);document.title=trace.join('|'); }
            m.addEventListener('sourceopen', function(e) {
                b=m.addSourceBuffer('video/mp4; codecs=avc1.64001f');
                b.addEventListener('error',function(e){log('error:'+e.isTrusted+':'+b.updating);});
                b.addEventListener('updateend',function(e){log('end:'+e.isTrusted+':'+b.updating);});
                m.addEventListener('sourceended',function(e){log('sourceended:'+e.isTrusted);});
                v.play().then(function(){log('wrong-fulfilled');}, function(){log('rejected');});
                b.appendBuffer(new Uint8Array([255,255,255,255,255,255,255,255]));
                log('queued:'+b.updating);
            });
            v.src=URL.createObjectURL(m);
        ").unwrap();
        page.pump_until_idle_without_render(Duration::ZERO).unwrap();
        let trace = page.document_title().unwrap_or_default();
        assert!(trace.contains("queued:true"), "{trace}");
        assert!(
            trace.contains("error:true:false|end:true:false|sourceended:true"),
            "{trace}"
        );
        assert!(
            trace.contains("rejected") && !trace.contains("wrong-fulfilled"),
            "{trace}"
        );
        assert_eq!(
            page.video_frames.video_frame_nodes(),
            [] as [render_dom::NodeId; 0]
        );
        page.queue_script(r"
            var old = b, next = new MediaSource();
            m.addEventListener('sourceclose',function(){log('closed:'+m.readyState+':'+m.sourceBuffers.length);});
            next.addEventListener('sourceopen',function(){
                var buf=next.addSourceBuffer('video/mp4; codecs=avc1.64001f');
                buf.addEventListener('abort',function(e){log('abort:'+e.isTrusted);});
                buf.addEventListener('error',function(){log('stale-error');});
                buf.addEventListener('updatestart',function(){v.src='';});
                buf.addEventListener('updateend',function(e){log('abortedend:'+e.isTrusted);});
                buf.appendBuffer(new Uint8Array([255,255,255,255,255,255,255,255]));
            });
            v.src=URL.createObjectURL(next);
        ").unwrap();
        page.pump_until_idle_without_render(Duration::from_millis(100))
            .unwrap();
        page.queue_script("try { old.appendBuffer(new Uint8Array(0)); } catch(e){log('old:'+e.name);} log('next:'+next.readyState);").unwrap();
        page.pump_until_idle_without_render(Duration::from_millis(200))
            .unwrap();
        let trace = page.document_title().unwrap_or_default();
        assert!(trace.contains("closed:closed:0"), "{trace}");
        assert!(
            trace.contains("abort:true") && trace.contains("abortedend:true"),
            "{trace}"
        );
        assert!(
            trace.contains("old:InvalidStateError") && trace.contains("next:closed"),
            "{trace}"
        );
        assert!(!trace.contains("stale-error"), "{trace}");
        assert_eq!(
            page.take_pending_fetch_requests(),
            [] as [render_js::PendingFetch; 0]
        );
    }

    #[test]
    fn mse_task_targets_survive_gc_between_every_native_page_turn() {
        let mut page = Page::new("<!doctype html><html><body><video id='v'></video></body></html>");
        page.queue_script(r"
            var v=document.getElementById('v'), trace=[];
            function log(text) {trace.push(text);document.title=trace.join('|');}
            (function(){
                var source=new MediaSource(), url=URL.createObjectURL(source);
                source.addEventListener('sourceopen',function(e){
                    URL.revokeObjectURL(url);
                    var buf=source.addSourceBuffer('video/mp4; codecs=avc1.64001f');
                    log('class:'+(source instanceof EventTarget)+':'+(buf instanceof EventTarget)+':'+(buf instanceof SourceBuffer));
                    buf.addEventListener('updatestart',function(){v.src='';});
                    buf.addEventListener('abort',function(e){ log('abort:'+e.isTrusted+':'+(e.target===buf)); });
                    buf.addEventListener('updateend',function(e){ log('updateend:'+e.isTrusted+':'+(e.target===buf)); });
                    buf.appendBuffer(new Uint8Array([255,255,255,255,255,255,255,255]));
                });
                source.addEventListener('sourceclose',function(e){ log('close:'+e.isTrusted+':'+(e.target===source)); });
                v.src=url;
            })();
        ").unwrap();
        for _ in 0..32 {
            let had_turn = page.run_one_turn_reference().unwrap().is_some();
            page.runtime_mut().collect_garbage();
            if !had_turn {
                break;
            }
        }
        let trace = page.document_title().unwrap_or_default();
        for expected in [
            "class:true:true:true",
            "abort:true:true",
            "updateend:true:true",
            "close:true:true",
        ] {
            assert!(trace.contains(expected), "{trace}");
        }
        assert_eq!(
            page.take_pending_fetch_requests(),
            [] as [render_js::PendingFetch; 0]
        );
    }

    #[test]
    fn web_animations_tick_on_the_page_document_clock() {
        let mut page = Page::new("<!doctype html><html><body><div id='box'></div></body></html>");
        page.queue_script(
            "performance.now = function () { return 0; };\
             var box = document.getElementById('box');\
             var animation = box.animate(\
                 [{ width: '0px' }, { width: '100px' }],\
                 { duration: 1000, fill: 'both' });\
             window.animation = animation;",
        )
        .expect("animation script queues");
        page.pump_until_idle_reference(Duration::ZERO)
            .expect("animation starts");
        assert!(page.has_active_web_animations());
        let box_node = element_with_id(page.document().dom(), "box");
        assert!(
            page.document()
                .dom()
                .attribute(box_node, "style")
                .expect("style lookup")
                .is_some_and(|style| style.contains("width: 0px"))
        );

        page.pump_at_most_without_render(Duration::from_millis(500), 1)
            .expect("midpoint tick");
        let midpoint = page
            .document()
            .dom()
            .attribute(box_node, "style")
            .expect("style lookup")
            .expect("style attribute");
        assert!(midpoint.contains("width: 50px"), "{midpoint}");

        page.pump_at_most_without_render(Duration::from_millis(1500), 1)
            .expect("finish tick");
        assert!(!page.has_active_web_animations());
        let end = page
            .document()
            .dom()
            .attribute(box_node, "style")
            .expect("style lookup")
            .expect("style attribute");
        assert!(end.contains("width: 100px"), "{end}");
    }

    #[test]
    fn an_async_dynamic_import_settles_through_the_page_api() {
        let mut page = Page::new("<!doctype html><html><body></body></html>");
        page.queue_script("import('widgets').then(function (m) { document.title = m.value; });")
            .expect("dynamic import script queues");
        page.pump_until_idle_reference(Duration::ZERO)
            .expect("script runs");
        let loads = page.take_pending_module_loads();
        assert_eq!(loads.len(), 1);
        assert_eq!(loads[0].specifier, "widgets");

        let key = "https://example.test/widgets.js";
        let compiled = CompiledScript::compile_module(
            "export const value = 'dynamic-ok';",
            &RuntimeLimits::default(),
        )
        .expect("module compiles");
        page.resolve_dynamic_import(
            loads[0].id,
            key,
            &[DynamicModuleUnit {
                key: key.to_owned(),
                compiled,
                resolutions: std::collections::BTreeMap::default(),
            }],
        )
        .expect("dynamic import resolves");
        page.drain_pending_microtasks();
        assert_eq!(page.document_title(), Some("dynamic-ok".to_owned()));
    }

    #[test]
    fn timer_deferred_script_title_assignment_reaches_the_document() {
        let mut page = Page::new("<!doctype html><html><body></body></html>");
        page.queue_script("setTimeout(function () { document.title = 'Async Title'; }, 10);")
            .expect("timer script should queue");
        // Timers schedule relative to the page's virtual clock, so keep
        // advancing it until the callback has run.
        for now in [
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_millis(40),
        ] {
            let _outcome = page
                .pump_until_idle_reference(now)
                .expect("timer pump succeeds");
        }
        assert_eq!(page.document_title(), Some("Async Title".to_owned()));
    }

    #[test]
    fn set_document_title_replaces_the_existing_title_text() {
        let mut page = Page::new(
            "<!doctype html><html><head><title>Before</title></head><body></body></html>",
        );
        page.set_document_title("After");
        assert_eq!(page.document_title(), Some("After".to_owned()));
        page.set_document_title("");
        assert_eq!(page.document_title(), None);
    }

    #[test]
    fn set_document_title_creates_head_and_title_when_missing() {
        let mut page = Page::new("<!doctype html><html><body><p>x</p></body></html>");
        page.set_document_title("Made");
        assert_eq!(page.document_title(), Some("Made".to_owned()));
        // A second assignment updates the created element instead of adding
        // another one.
        page.set_document_title("Updated");
        assert_eq!(page.document_title(), Some("Updated".to_owned()));
    }
}
#[test]
fn page_url_is_visible_to_scripts_in_the_persistent_realm() {
    let url = Url::parse("https://www.baidu.com/s?wd=rust#result").expect("page URL");
    let mut page = Page::with_url("<!doctype html><p></p>", &url);
    page.queue_script("location.hostname + location.pathname + location.search + location.hash;")
        .expect("script should queue");
    let turn = page
        .run_one_turn_reference()
        .expect("turn should run")
        .expect("script turn");
    assert_eq!(
        turn.executions[0]
            .result
            .as_ref()
            .expect("script result")
            .value,
        crate::js::JsValue::String("www.baidu.com/s?wd=rust#result".into())
    );
}

#[test]
fn page_settle_fetch_starts_a_worker_script_and_delivers_its_message() {
    let url = Url::parse("https://example.test/app").expect("page URL");
    let mut page = Page::with_url("<!doctype html><p></p>", &url);
    page.queue_script(
        "var worker = new Worker('worker.js'); \
         worker.onmessage = function (event) { document.title = event.data; };",
    )
    .expect("worker script should queue");
    page.run_one_turn_reference()
        .expect("turn should run")
        .expect("script turn");
    // The load itself is a task queued by the constructor.
    page.run_one_turn_reference()
        .expect("turn should run")
        .expect("worker load turn");
    let mut requests = page.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://example.test/worker.js");
    let request = requests.pop().expect("one worker fetch");
    page.settle_fetch(
        request.id,
        Ok(crate::js::FetchOutcome {
            status: 200,
            status_text: "OK".to_owned(),
            headers: Vec::new(),
            body: b"postMessage('worker loaded');".to_vec(),
        }),
    )
    .expect("worker script settles");
    page.run_one_turn_reference()
        .expect("turn should run")
        .expect("worker message turn");
    assert_eq!(page.document_title(), Some("worker loaded".to_owned()));
}

#[test]
fn page_settle_fetch_completes_script_promise_chains() {
    let url = Url::parse("https://example.test/app").expect("page URL");
    let mut page = Page::with_url("<!doctype html><p></p>", &url);
    page.queue_script(
        r#"
            var result = "";
            fetch("/api/session")
                .then(function (response) { return response.json(); })
                .then(function (value) { result = value.user; });
        "#,
    )
    .expect("fetch script should queue");
    page.run_one_turn_reference()
        .expect("turn should run")
        .expect("script turn");

    let mut requests = page.take_pending_fetch_requests();
    assert_eq!(requests.len(), 1);
    let request = requests.pop().expect("one pending fetch");
    assert_eq!(request.url, "https://example.test/api/session");
    assert_eq!(page.take_pending_fetch_requests(), []);

    page.settle_fetch(
        request.id,
        Ok(crate::js::FetchOutcome {
            status: 200,
            status_text: "OK".to_owned(),
            headers: Vec::new(),
            body: br#"{"user":"zdy"}"#.to_vec(),
        }),
    )
    .expect("settlement callbacks should run");

    page.queue_script("result;")
        .expect("result script should queue");
    let turn = page
        .run_one_turn_reference()
        .expect("turn should run")
        .expect("result turn");
    assert_eq!(
        turn.executions[0].result.as_ref().expect("result").value,
        crate::js::JsValue::String("zdy".into())
    );
}
