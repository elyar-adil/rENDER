#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::if_not_else,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::needless_ifs,
    clippy::too_many_lines,
    clippy::wrong_self_convention
)]

use crate::JsError;
use crate::JsErrorKind;
use crate::JsSymbol;
use crate::JsValue;
use crate::ObjectId;
use crate::Realm;
use crate::RealmId;
use crate::RuntimeLimits;
use crate::ScriptOutcome;
use crate::parser::Statement;
use crate::runtime::convert::required_argument;
use crate::runtime::eval::Completion;
use crate::runtime::types::CallFrame;
use crate::runtime::types::ClassFrame;
use crate::runtime::types::PromiseRecord;
use crate::runtime::types::RegexRecord;
use crate::runtime::types::UserFunction;
use crate::utf16::JsString;
use crate::value::ErrorKind;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use render_css::computed::ComputedStyle;
use render_dom::Dom;
use render_dom::DomError;
use render_dom::DomRevision;
use render_dom::NodeId;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
pub(crate) use types::{BindingRead, Environment};
use url::Url;

use self::nested::{BrowsingContextRecord, FrameState, InternalTask};

mod async_iteration;
#[cfg(test)]
mod bigint_tests;
mod body_load;
pub(crate) mod builtins;
#[cfg(test)]
mod call_path_tests;
mod class;
mod convert;
mod coroutine;
mod coroutine_run;
#[cfg(test)]
mod coroutine_tests;
#[cfg(test)]
mod cssom_tests;
#[cfg(test)]
mod dialog_tests;
mod disposal;
mod document_write;
#[cfg(test)]
mod document_write_tests;
#[cfg(test)]
mod dom_tests;
mod element_scroll;
mod eval;
mod eval_code;
#[cfg(test)]
mod eval_code_tests;
#[cfg(test)]
mod event_tests;
#[cfg(test)]
mod explicit_resource_tests;
mod finalization_registry;
mod for_in;
mod gc;
#[cfg(test)]
mod language_tests;
mod module;
mod numeric_vm;
#[cfg(test)]
mod range_tests;
#[cfg(test)]
mod tagged_template_tests;
mod weak_ref;
pub use module::{DynamicModuleUnit, InlineModuleSource, ModuleLoader, PendingModuleLoad};
mod named_access;
mod nested;
pub use nested::{DocumentLoader, NestedScriptAudit, NestedScriptAuditRecord};
#[cfg(test)]
mod form_tests;
#[cfg(test)]
mod module_tests;
#[cfg(test)]
mod named_access_tests;
#[cfg(test)]
mod nested_tests;
#[cfg(test)]
mod prelude_tests;
#[cfg(test)]
mod realm_tests;
#[cfg(test)]
mod shadow_tests;
#[cfg(test)]
mod streams_tests;
pub(crate) mod types;
mod worker;

#[cfg(test)]
mod temporal_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod using_tests;
#[cfg(test)]
mod worker_tests;

pub use types::{
    ConsoleLevel, ConsoleMessage, DocumentReadyState, ElementMetrics, ElementRect,
    ElementScrollOffsets, FetchCredentials, FetchOutcome, FormSubmissionRequest, GeometryHost,
    GeometrySnapshot, HistoryRequest, JsMicrotask, NavigationRequest, PendingFetch, ScrollRequest,
    TimerEntry, TimerHandler, TimerKind, TimerRequest, ViewportGeometryProjection,
};

/// Whether a history change may point `new` at the document URL `current`.
///
/// Tuple origins compare exactly. A `file:` document has an opaque origin in
/// the URL model, yet browsers let its script move between files, so every
/// `file:` URL shares one origin here. Other opaque origins match nothing.
fn same_history_origin(new: &Url, current: &Url) -> bool {
    if new.scheme() != current.scheme() {
        return false;
    }
    match (new.origin(), current.origin()) {
        (url::Origin::Tuple(..), url::Origin::Tuple(..)) => new.origin() == current.origin(),
        _ => new.scheme() == "file",
    }
}

#[derive(Debug)]
struct ProjectedGeometryCache {
    origin: (u32, u32),
    metrics: BTreeMap<u64, ElementMetrics>,
}

#[derive(Debug)]
struct QuerySnapshot {
    root: NodeId,
    revision: DomRevision,
    selectors: Rc<render_css::selector::SelectorList>,
    nodes: Vec<NodeId>,
}

/// A function object owns one entry. Returning a slot to the table drops
/// its closed-over environments and source code. Active invocations and
/// suspended generators hold their own reference to the code they execute.
#[derive(Debug, Default)]
struct FunctionTable {
    entries: Vec<Option<Rc<UserFunction>>>,
    free: Vec<usize>,
}

impl FunctionTable {
    fn insert(&mut self, function: Rc<UserFunction>) -> usize {
        if let Some(index) = self.free.pop() {
            self.entries[index] = Some(function);
            index
        } else {
            let index = self.entries.len();
            self.entries.push(Some(function));
            index
        }
    }

    fn release(&mut self, index: usize) {
        if self.entries[index].take().is_some() {
            self.free.push(index);
        }
    }

    fn get(&self, index: usize) -> Option<&Rc<UserFunction>> {
        self.entries.get(index)?.as_ref()
    }

    fn get_mut(&mut self, index: usize) -> Option<&mut Rc<UserFunction>> {
        self.entries.get_mut(index)?.as_mut()
    }
}

/// Each `RegExp` wrapper owns one record. Sweeping the wrapper drops its
/// compiled pattern reference (except for the bounded compilation cache).
/// Recycled slots cannot be reached by a swept wrapper's generational `ObjectId`.
#[derive(Debug, Default)]
struct RegexTable {
    entries: Vec<Option<RegexRecord>>,
    free: Vec<usize>,
}

impl RegexTable {
    fn insert(&mut self, record: RegexRecord) -> usize {
        if let Some(index) = self.free.pop() {
            self.entries[index] = Some(record);
            index
        } else {
            let index = self.entries.len();
            self.entries.push(Some(record));
            index
        }
    }

    fn release(&mut self, index: usize) {
        if self.entries[index].take().is_some() {
            self.free.push(index);
        }
    }

    fn get(&self, index: usize) -> Option<&RegexRecord> {
        self.entries.get(index)?.as_ref()
    }
}

impl std::ops::Index<usize> for RegexTable {
    type Output = RegexRecord;

    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("live RegExp record")
    }
}

impl std::ops::IndexMut<usize> for RegexTable {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.entries[index].as_mut().expect("live RegExp record")
    }
}

/// A realm-owning interpreter instance. DOM wrappers retain stable `NodeId`
/// identities, never Rust references, across calls to [`Self::execute`].
// The bools are independent runtime states (strictness, prelude install,
// write-stream open, error reporting), not a state machine; splitting them
// into enums would rename facts, not remove them.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
pub struct JsRuntime {
    realm: Realm,
    /// Functions embedders defined with `define_host_function`, indexed by the
    /// `NativeFunction::Host` that calls them.
    host_functions: Vec<HostFunction>,
    limits: RuntimeLimits,
    /// Heap occupancy at which the next collection is attempted. It trails the
    /// live set by a headroom so a page whose long-lived heap sits just below
    /// the hard limit does not collect on every allocation.
    gc_threshold_objects: usize,
    steps_remaining: usize,
    calls_active: usize,
    dom_nodes_created: usize,
    environment: Vec<Environment>,
    /// Scope chains moved aside while another chain runs. Each frame keeps a
    /// whole chain alive as one root, so suspending a call moves its `Vec`
    /// instead of cloning every environment handle. They are held here, not
    /// only in the caller's Rust locals, so a collection during the call still
    /// sees them.
    suspended_environments: Vec<Vec<Environment>>,
    /// Finished call-chain vectors kept for reuse, so a call does not allocate
    /// a fresh `Vec` for the environment chain every time.
    environment_pool: Vec<Vec<Environment>>,
    /// Finished call environments whose bindings maps were not captured by a
    /// closure, kept so a call reuses the `Rc<RefCell<...>>` allocation and
    /// hash-table capacity instead of building them again.
    call_environment_pool: Vec<Environment>,
    /// Declared modules by key (the module's absolute URL), one map per realm,
    /// indexed by [`RealmId`]. A module belongs to the realm that declared it.
    modules: Vec<BTreeMap<String, module::ModuleRecord>>,
    /// The host's module loader, which dynamic `import()` and `load_module` fetch through.
    module_loader: Option<Box<dyn module::ModuleLoader>>,
    /// The count of modules that have begun asynchronous evaluation, which orders their completion.
    async_evaluation_count: u64,
    /// Whether the self-hosted built-ins in `prelude.js` have been installed.
    prelude_installed: bool,
    /// Labels written directly in front of the loop about to run.
    pending_loop_labels: Vec<String>,
    /// Generator and async activations, by id; `None` while one is running.
    coroutines: Vec<Option<coroutine_run::Coroutine>>,
    /// Compiled coroutine bodies, by function index.
    coroutine_code: BTreeMap<usize, std::rc::Rc<coroutine::CoroutineCode>>,
    /// Request queues and states of the async generators, by coroutine index.
    async_generators: async_iteration::AsyncGenerators,
    /// The error the prelude failed with, if it did; a test pins this to `None`.
    prelude_error: Option<JsError>,
    /// Parsed function code, shared with every call. A call only bumps the
    /// `Rc`; cloning the body, parameter list and captured chain per call
    /// dominated the interpreter's cost on large bundles.
    functions: FunctionTable,
    /// Class context of each active user-function call, for `super`,
    /// `new.target`, and field initialization.
    class_frames: Vec<ClassFrame>,
    /// Strictness of the top-level script code that is running, used when no
    /// [`ClassFrame`] is active (ECMA-262 11.2.2 and 16.1.7).
    root_strict: bool,
    /// Inside a native builtin invoked on a primitive receiver this carries
    /// that primitive, so the method helpers read it without first
    /// materialising a wrapper object. Saved and restored per call, so a
    /// callback that runs while it is set observes its own receiver instead.
    primitive_receiver: Option<JsValue>,
    /// `new.target` of each active construction, `Undefined` for plain calls.
    new_target_stack: Vec<JsValue>,
    /// Arrays being stringified right now, so a cycle ends instead of recursing.
    arrays_joining: Vec<ObjectId>,
    /// Counter allocating class-unique private-name ids.
    next_private_id: u64,
    promises: Vec<PromiseRecord>,
    /// The `alreadyResolved` flag of each resolving-function pair, indexed by
    /// the pair number a settlement function carries.
    promise_pairs_resolved: Vec<bool>,
    // ECMA-262 [[KeptAlive]] is agent-wide, not per Realm. The embedding
    // clears it only after a completed microtask checkpoint.
    kept_weak_objects: BTreeSet<ObjectId>,
    kept_weak_symbols: BTreeMap<u64, JsSymbol>,
    pending_microtasks: Vec<JsMicrotask>,
    /// How many leading entries of `pending_microtasks` have already been
    /// handed out by [`Self::take_next_microtask`]. The rest stay in the
    /// runtime, where the collector marks them, until they run.
    microtask_cursor: usize,
    /// Entries created by `performance.mark` / `performance.measure`. They
    /// are ordinary objects returned to script and also kept here so
    /// `getEntries*` can return them; the collector marks this list.
    performance_entries: Vec<ObjectId>,
    /// Objects owned by microtasks that an embedding has queued outside the
    /// runtime's queue (the page event loop). The collector treats them as
    /// roots; the embedding refreshes the set before each runnable.
    external_microtask_roots: Vec<ObjectId>,
    /// Byte offset of the statement being evaluated, for attributing a
    /// resource-limit error (which has no natural source node) to a position.
    last_statement_offset: usize,
    numeric_vm_enabled: bool,
    numeric_vm_stats_enabled: bool,
    numeric_vm_stats: numeric_vm::Stats,
    next_listener_id: u64,
    event_listeners: BTreeMap<NodeId, types::ListenerMap>,
    /// Standalone `EventTarget` instances share one registry. These keys are weak.
    object_event_listeners: BTreeMap<ObjectId, types::ListenerMap>,
    /// DOM video wrappers retain their node identity while sharing the real
    /// media pipeline with the standalone media host implementation.
    dom_video_states: BTreeMap<ObjectId, crate::value::VideoElementState>,
    /// Weak handles for standalone Video/Audio hosts with pending or loaded
    /// media. A transfer roots its target separately until settlement.
    active_standalone_media: Vec<ObjectId>,
    native_background_mse: bool,
    experimental_paired_mse: bool,
    audio_output: Option<crate::video::AudioOutputFactory>,
    media_source_registry: crate::video::source_registry::MediaSourceRegistry,
    media_source_observed_revision: Option<DomRevision>,
    media_tasks_active: bool,
    /// Per-event dispatch state, present only while the event is dispatched.
    event_flags: BTreeMap<ObjectId, types::EventFlags>,
    click_in_progress: BTreeSet<NodeId>,
    event_handlers: BTreeMap<NodeId, BTreeMap<String, ObjectId>>,
    script_handler_contents: BTreeMap<NodeId, BTreeMap<String, body_load::ScriptHandlerContent>>,
    /// The document base URL that reflected URL attributes resolve against,
    /// keyed by document and DOM revision (see `reflect.rs`). A parser can
    /// create multiple independent documents at the same arena revision.
    reflection_base_cache: Option<(NodeId, DomRevision, Option<url::Url>)>,
    /// Global lexical declarations of each realm, indexed by [`RealmId`].
    global_bindings: Vec<types::GlobalBindingMap>,
    /// Shared binding-name keys for the call-path bindings every function
    /// environment gets, so declaring them never allocates a String.
    this_binding_key: types::BindingKey,
    arguments_binding_key: types::BindingKey,
    timers: BTreeMap<u64, TimerEntry>,
    next_timer_id: u64,
    pending_timer_requests: Vec<TimerRequest>,
    /// The `Atomics.waitAsync` waiters that have not been notified or timed out,
    /// in the order they began waiting (ECMA-262 25.4.3.14 `AddWaiter`).
    atomics_waiters: Vec<types::AtomicsWaiter>,
    agent_can_suspend: bool,
    agent_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    next_atomics_waiter_id: u64,
    ready_state: DocumentReadyState,
    pending_history_requests: Vec<HistoryRequest>,
    history_index: usize,
    pending_navigations: Vec<NavigationRequest>,
    /// One opener-free auxiliary navigation can consume a host click.
    can_open_tab: bool,
    requested_tab: Option<Url>,
    pending_scroll_requests: Vec<ScrollRequest>,
    pending_form_submissions: Vec<FormSubmissionRequest>,
    /// Forms whose "firing submission events" flag is set (HTML §4.10.21.3):
    /// a `requestSubmit()` made while the form's `submit` event is being
    /// dispatched returns without submitting.
    forms_firing_submission_events: Vec<NodeId>,
    /// Network transfers queued by `fetch()`/`XMLHttpRequest`, drained by the
    /// embedding through [`Self::take_pending_fetch_requests`].
    pending_fetch_requests: Vec<PendingFetch>,
    /// Fetch id -> promise record index for promise-returning transfers.
    /// Removed on settle so re-fetching ids cannot leak entries.
    pending_fetch_promises: BTreeMap<u64, usize>,
    /// Fetch id -> object the GC must keep alive until settle (the promise
    /// object for `fetch()`, the XHR instance for `XMLHttpRequest`).
    pending_fetch_targets: BTreeMap<u64, ObjectId>,
    next_fetch_id: u64,
    /// Dynamic `import()` requests waiting for the embedding's asynchronous
    /// loader, drained through [`Self::take_pending_module_loads`].
    pending_module_loads: Vec<PendingModuleLoad>,
    /// Import id -> promise/object/phase, kept until the load settles.
    pending_module_imports: BTreeMap<u64, module::PendingModuleImportState>,
    /// Parser-inserted child module graphs, separate from import promises.
    pending_frame_modules: BTreeMap<u64, nested::FrameModuleScript>,
    /// Exact child realm/URL module graphs (never the shared HTTP cache).
    child_module_loads: BTreeMap<module::ChildModuleKey, module::ChildModuleLoad>,
    /// Import id -> promise object the GC must keep alive until settle.
    pending_module_targets: BTreeMap<u64, ObjectId>,
    next_module_load_id: u64,
    regexes: RegexTable,
    /// Compiled patterns by `(source, flags)`, so a regex literal evaluated
    /// again (in a loop, or a function called repeatedly) is not compiled again.
    regex_cache: std::collections::HashMap<(String, String), std::rc::Rc<crate::regex::Compiled>>,
    /// Syntax only. Matches and scope belong to the current DOM operation.
    selector_cache: std::collections::HashMap<JsString, Rc<render_css::selector::SelectorList>>,
    query_snapshots: std::collections::VecDeque<QuerySnapshot>,
    console_messages: Vec<ConsoleMessage>,
    /// Window listeners by event type, one map per realm, indexed by
    /// [`RealmId`]: a browsing context's `window` is not the page's.
    window_event_handlers: Vec<types::ListenerMap>,
    body_load_content: Vec<Option<body_load::BodyLoadContent>>,
    /// The browsing context each realm is, indexed by [`RealmId`].
    contexts: Vec<BrowsingContextRecord>,
    /// The state of each connected iframe. See [`FrameState`].
    frames: BTreeMap<NodeId, FrameState>,
    /// The documents a script made, and the realm each belongs to. See
    /// `builtins::dom_document`.
    created_documents: BTreeMap<NodeId, builtins::dom_document::CreatedDocument>,
    /// The realm each active call was made from, innermost last.
    caller_realms: Vec<RealmId>,
    /// Work the runtime has scheduled for itself, keyed by the timer id that
    /// the embedding drains through [`Self::take_pending_timer_requests`].
    internal_tasks: BTreeMap<u64, InternalTask>,
    /// The revision of the DOM the last nested-context scan saw, so a scan runs
    /// only when the tree changed.
    nested_scan_revision: Option<DomRevision>,
    /// Supplies the text of documents and scripts that nested browsing contexts
    /// load by URL.
    document_loader: Option<Box<dyn DocumentLoader>>,
    /// Network-backed frame navigation and classic script loading. Never blocks the runtime.
    pending_nested_fetches: BTreeMap<u64, nested::NestedFetch>,
    nested_scripts: BTreeMap<NodeId, nested::FrameScriptQueue>,
    /// Explicit diagnostic mode; ordinary pages never emit child-script URLs.
    nested_script_audit: Option<nested::NestedScriptAudit>,
    frame_sources: BTreeMap<NodeId, nested::FrameSource>,
    next_frame_generation: u64,
    frames_loading: BTreeSet<NodeId>,
    frames_ready_for_window_load: BTreeMap<NodeId, (u64, RealmId)>,
    pending_page_load: bool,
    nested_network_allowed: bool,
    nested_meta_csp: Option<(DomRevision, bool)>,
    /// Dedicated workers by id. A worker is an isolated realm in this runtime
    /// (see [`worker`] for the execution model).
    workers: BTreeMap<u64, worker::WorkerRecord>,
    next_worker_id: u64,
    /// Fetch id -> worker whose classic script that transfer loads.
    pending_worker_scripts: BTreeMap<u64, u64>,
    next_symbol_id: u64,
    /// `Symbol.for` registry: registry key -> symbol id.
    global_symbol_registry: BTreeMap<String, u64>,
    /// Active JavaScript call frames for stack traces and diagnostics.
    call_stack: Vec<CallFrame>,
    /// Objects a `ToObject` call boxed that are still referenced only from the
    /// interpreter's own Rust frames, not from any script-visible slot. The
    /// collector treats them as roots so a collection triggered by a later
    /// allocation in the same builtin cannot tombstone a live wrapper.
    transient_roots: Vec<ObjectId>,
    /// An exception returned to the embedding remains inspectable until the
    /// next script or microtask execution (even if the host collects first).
    last_escaped_error: Option<ObjectId>,
    /// Byte offsets where each source line starts, for error positioning.
    source_line_starts: Vec<usize>,
    /// The URL of the classic script that [`Self::execute_with_filename`] is
    /// running. An uncaught error reports it as the error event's `filename`;
    /// `None` reports the document's URL, as for an inline script.
    script_filename: Option<String>,
    /// The script elements whose classic scripts are executing, innermost
    /// last. `document.currentScript` reads the last one, and a
    /// `document.write` inside a parser-created script inserts right after
    /// it (see [`document_write`]).
    parser_script_owners: Vec<NodeId>,
    /// Whether each running script is a module, innermost last: `true` while
    /// module code executes, `false` for a classic script.
    /// `document.write` from a module is ignored (HTML §8.4.3).
    active_script_kinds: Vec<bool>,
    /// The open `document.write` streams. See [`document_write`].
    write_sessions: Vec<document_write::WriteSession>,
    /// Bumped by every `document.open()`, so a write session taken out while
    /// a nested script runs can tell that its stream was reset under it.
    write_stream_epoch: u64,
    /// The `error` event that [`Self::report_uncaught_error`] is dispatching. Its
    /// listeners see an `ErrorEvent`, which is what selects the five-argument
    /// `window.onerror` form.
    pending_error_event: Option<ObjectId>,
    /// JS-visible cookies (`document.cookie`), keyed by name.
    js_cookie_jar: BTreeMap<String, String>,
    /// Raw `document.cookie = ...` assignments, drained by the embedding and
    /// applied to its HTTP cookie jar.
    pending_cookie_writes: Vec<String>,
    /// The `returnValue` of each dialog (HTML §4.11.2): internal state, not a
    /// reflection, so a script-defined `returnValue` setter is not invoked.
    dialog_return_values: BTreeMap<NodeId, String>,
    random_state: u64,
    element_geometry: BTreeMap<u64, ElementRect>,
    element_metrics: BTreeMap<u64, ElementMetrics>,
    element_geometry_revision: Option<DomRevision>,
    viewport_geometry_projection: Option<std::sync::Arc<dyn ViewportGeometryProjection>>,
    projected_geometry: Option<ProjectedGeometryCache>,
    element_scroll_offsets: ElementScrollOffsets,
    pending_element_scroll: Vec<NodeId>,
    element_scroll_generation: u64,
    geometry_host: Option<Box<dyn GeometryHost>>,
    /// Committed or synchronously refreshed cascade values, keyed by DOM
    /// node. Runtime-only embedders still fall back to inline/initial values.
    computed_styles: BTreeMap<NodeId, ComputedStyle>,
    computed_styles_revision: DomRevision,
    /// One bounded, exact-source inline CSSOM parse result, never a second
    /// source of truth for the DOM's style attribute.
    inline_cssom_cache: std::cell::RefCell<Option<builtins::style::InlineCssomCache>>,
    /// Viewport, interaction, external sheets and font changes can invalidate
    /// the style snapshot without changing the DOM revision.
    computed_styles_invalidated: bool,
    viewport: ElementRect,
    /// Device pixel ratio exposed as `window.devicePixelRatio` (CSSOM View
    /// §4.2). Viewport and element geometry stay in CSS pixels; only this ratio
    /// ties them to the physical raster the embedder presents.
    device_pixel_ratio: f64,
    intersection_observers: Vec<ObjectId>,
    resize_observers: Vec<ObjectId>,
    mutation_observers: Vec<ObjectId>,
    /// Every `MediaQueryList` this realm has produced, kept so a viewport change
    /// can re-evaluate them. The list is a *registry*, not a root: a list script
    /// has dropped is still evaluated (CSSOM says `matches` tracks the viewport
    /// for as long as the object exists) but collects like any other object, and
    /// `gc_identity_roots` does not include it.
    media_query_lists: Vec<ObjectId>,
    /// Highest DOM revision already copied into observer queues.
    mutation_seen_revision: DomRevision,
    /// The embedder's 2D canvas host; `None` leaves `getContext` answering `null`.
    canvas_host: Option<Box<dyn crate::canvas::CanvasHost>>,
    /// Annex B.2.5 legacy `RegExp` static values, updated by every successful
    /// built-in match and read by `RegExp.$1`..`$9` and their aliases.
    legacy_regexp: Vec<crate::runtime::builtins::regexp::LegacyRegExpState>,
    /// The `CanvasRenderingContext2D` object of each canvas, so that repeated
    /// `getContext` calls return the same object. Rooted for the collector.
    canvas_contexts: BTreeMap<crate::canvas::CanvasId, ObjectId>,
    /// The gradient object of each host registry id, so `fillStyle` reads
    /// back the same `CanvasGradient` that was assigned (HTML §4.12.5.1.3).
    canvas_gradient_objects: BTreeMap<u64, ObjectId>,
    next_gradient_id: u64,
}

impl From<DomError> for JsError {
    fn from(error: DomError) -> Self {
        Self::from_dom(&error)
    }
}

/// The self-hosted standard library; see `JsRuntime::ensure_prelude`.
const PRELUDE_SOURCE: &str = include_str!("../prelude.js");
/// `IndexedDB`, self-hosted in `prelude_indexeddb.js` and installed after the
/// other built-ins.
const INDEXEDDB_PRELUDE_SOURCE: &str = include_str!("../prelude_indexeddb.js");
/// Web Animations API core, self-hosted after the DOM and CSSOM preludes.
const WEB_ANIMATIONS_PRELUDE_SOURCE: &str = include_str!("../prelude_web_animations.js");
/// The ECMAScript built-ins written in JavaScript, which every realm gets.
const INTRINSICS_PRELUDE_SOURCE: &str = include_str!("../prelude_intrinsics.js");

/// A Rust function an embedder installs in the realm with
/// [`JsRuntime::define_host_function`]. It receives the arguments of each call.
pub type HostFunction = fn(&mut JsRuntime, &mut Dom, &[JsValue]) -> Result<JsValue, JsError>;

impl JsRuntime {
    /// The iframe elements that currently display a loaded nested document,
    /// each mapped to that document's root node and base URL.
    ///
    /// The embedding renderer uses this to lay out and paint a frame's own
    /// document without cloning the DOM: both roots live in the same arena and
    /// node ids stay stable. A frame that has not loaded yet (or was refused a
    /// realm) is absent, so it paints only its own box.
    #[must_use]
    pub fn frame_documents(&self) -> BTreeMap<NodeId, (NodeId, Url)> {
        self.frames
            .iter()
            .filter_map(|(frame, state)| {
                let FrameState::Realm(realm) = state else {
                    return None;
                };
                let context = &self.contexts[realm.0];
                Some((*frame, (context.document?, context.base.clone())))
            })
            .collect()
    }

    #[must_use]
    ///
    /// # Panics
    ///
    /// The built-in `about:blank` URL is a constant and always parses.
    pub fn new(dom: &Dom) -> Self {
        Self::with_url(
            dom,
            &Url::parse("about:blank").expect("about:blank is a valid URL"),
        )
    }

    #[must_use]
    pub fn with_url(dom: &Dom, document_url: &Url) -> Self {
        Self::with_limits_and_url(dom, RuntimeLimits::default(), document_url)
    }

    #[must_use]
    ///
    /// # Panics
    ///
    /// The built-in `about:blank` URL is a constant and always parses.
    pub fn with_limits(dom: &Dom, limits: RuntimeLimits) -> Self {
        Self::with_limits_and_url(
            dom,
            limits,
            &Url::parse("about:blank").expect("about:blank is a valid URL"),
        )
    }

    #[must_use]
    pub fn with_limits_and_url(dom: &Dom, limits: RuntimeLimits, document_url: &Url) -> Self {
        let mut realm = Realm::bootstrap(dom.document(), document_url);
        // The page is a top-level window: its own parent and top, and no frame element.
        let global = realm.global_object();
        realm.set_frame_relations(RealmId::default(), global, global, JsValue::Null);
        Self {
            realm,
            host_functions: Vec::new(),
            gc_threshold_objects: gc::MIN_GC_HEADROOM.min(limits.max_heap_objects / 4),
            steps_remaining: limits.max_execution_steps,
            calls_active: 0,
            dom_nodes_created: 0,
            environment: Vec::new(),
            suspended_environments: Vec::new(),
            environment_pool: Vec::new(),
            call_environment_pool: Vec::new(),
            modules: vec![BTreeMap::new()],
            module_loader: None,
            async_evaluation_count: 0,
            prelude_installed: false,
            pending_loop_labels: Vec::new(),
            coroutines: Vec::new(),
            coroutine_code: BTreeMap::new(),
            async_generators: BTreeMap::new(),
            prelude_error: None,
            script_filename: None,
            pending_error_event: None,
            functions: FunctionTable::default(),
            class_frames: Vec::new(),
            root_strict: false,
            primitive_receiver: None,
            new_target_stack: Vec::new(),
            arrays_joining: Vec::new(),
            next_private_id: 1,
            promises: Vec::new(),
            promise_pairs_resolved: Vec::new(),
            kept_weak_objects: BTreeSet::new(),
            kept_weak_symbols: BTreeMap::new(),
            pending_microtasks: Vec::new(),
            microtask_cursor: 0,
            performance_entries: Vec::new(),
            external_microtask_roots: Vec::new(),
            last_statement_offset: 0,
            numeric_vm_enabled: std::env::var_os("RENDER_JS_NO_BYTECODE").is_none()
                && !Self::statement_trace_enabled()
                && !Self::depth_trace_enabled()
                && !Self::binding_trace_enabled()
                && !Self::step_trace_enabled()
                && !Self::frame_offsets_enabled(),
            numeric_vm_stats_enabled: std::env::var_os("RENDER_JS_BYTECODE_STATS").is_some(),
            numeric_vm_stats: numeric_vm::Stats::default(),
            event_listeners: BTreeMap::new(),
            next_listener_id: 0,
            object_event_listeners: BTreeMap::new(),
            dom_video_states: BTreeMap::new(),
            active_standalone_media: Vec::new(),
            native_background_mse: false,
            experimental_paired_mse: false,
            audio_output: None,
            media_source_registry: crate::video::source_registry::MediaSourceRegistry::default(),
            media_source_observed_revision: None,
            media_tasks_active: false,
            event_flags: BTreeMap::new(),
            click_in_progress: BTreeSet::new(),
            event_handlers: BTreeMap::new(),
            script_handler_contents: BTreeMap::new(),
            reflection_base_cache: None,
            global_bindings: vec![types::GlobalBindingMap::default()],
            this_binding_key: Rc::from("this"),
            arguments_binding_key: Rc::from("arguments"),
            timers: BTreeMap::new(),
            next_timer_id: 1,
            pending_timer_requests: Vec::new(),
            atomics_waiters: Vec::new(),
            agent_can_suspend: false,
            agent_stop: None,
            next_atomics_waiter_id: 1,
            ready_state: DocumentReadyState::Loading,
            pending_history_requests: Vec::new(),
            history_index: 0,
            pending_navigations: Vec::new(),
            can_open_tab: false,
            requested_tab: None,
            pending_scroll_requests: Vec::new(),
            pending_form_submissions: Vec::new(),
            forms_firing_submission_events: Vec::new(),
            pending_fetch_requests: Vec::new(),
            pending_fetch_promises: BTreeMap::new(),
            pending_fetch_targets: BTreeMap::new(),
            next_fetch_id: 1,
            pending_module_loads: Vec::new(),
            pending_module_imports: BTreeMap::new(),
            pending_frame_modules: BTreeMap::new(),
            child_module_loads: BTreeMap::new(),
            pending_module_targets: BTreeMap::new(),
            next_module_load_id: 1,
            regexes: RegexTable::default(),
            regex_cache: std::collections::HashMap::new(),
            selector_cache: std::collections::HashMap::new(),
            query_snapshots: std::collections::VecDeque::new(),
            console_messages: Vec::new(),
            window_event_handlers: vec![BTreeMap::new()],
            body_load_content: vec![None],
            contexts: vec![BrowsingContextRecord::own(
                Some(dom.document()),
                document_url.clone(),
                None,
            )],
            frames: BTreeMap::new(),
            created_documents: BTreeMap::new(),
            caller_realms: Vec::new(),
            internal_tasks: BTreeMap::new(),
            nested_scan_revision: None,
            document_loader: None,
            pending_nested_fetches: BTreeMap::new(),
            nested_scripts: BTreeMap::new(),
            nested_script_audit: None,
            frame_sources: BTreeMap::new(),
            next_frame_generation: 1,
            frames_loading: BTreeSet::new(),
            frames_ready_for_window_load: BTreeMap::new(),
            pending_page_load: false,
            nested_network_allowed: false,
            nested_meta_csp: None,
            workers: BTreeMap::new(),
            next_worker_id: 1,
            pending_worker_scripts: BTreeMap::new(),
            next_symbol_id: crate::value::FIRST_DYNAMIC_SYMBOL_ID,
            global_symbol_registry: BTreeMap::new(),
            call_stack: Vec::new(),
            transient_roots: Vec::new(),
            last_escaped_error: None,
            source_line_starts: Vec::new(),
            parser_script_owners: Vec::new(),
            active_script_kinds: Vec::new(),
            write_sessions: Vec::new(),
            write_stream_epoch: 0,
            js_cookie_jar: BTreeMap::new(),
            pending_cookie_writes: Vec::new(),
            dialog_return_values: BTreeMap::new(),
            random_state: {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0x2545_F491_4F6C_DD1D, |duration| {
                        u64::from(duration.subsec_nanos())
                    })
                    ^ 0x9E37_79B9_7F4A_7C15;
                nanos | 1
            },
            element_geometry: BTreeMap::new(),
            element_metrics: BTreeMap::new(),
            element_geometry_revision: None,
            viewport_geometry_projection: None,
            projected_geometry: None,
            element_scroll_offsets: BTreeMap::new(),
            pending_element_scroll: Vec::new(),
            element_scroll_generation: 0,
            geometry_host: None,
            computed_styles: BTreeMap::new(),
            computed_styles_revision: dom.revision(),
            inline_cssom_cache: std::cell::RefCell::new(None),
            computed_styles_invalidated: true,
            viewport: ElementRect {
                x: 0.0,
                y: 0.0,
                width: 1_024.0,
                height: 768.0,
            },
            device_pixel_ratio: 1.0,
            intersection_observers: Vec::new(),
            resize_observers: Vec::new(),
            mutation_observers: Vec::new(),
            media_query_lists: Vec::new(),
            mutation_seen_revision: dom.revision(),
            canvas_host: None,
            legacy_regexp: vec![crate::runtime::builtins::regexp::LegacyRegExpState::default()],
            canvas_contexts: BTreeMap::new(),
            canvas_gradient_objects: BTreeMap::new(),
            next_gradient_id: 1,
            limits,
        }
    }

    #[must_use]
    pub const fn realm(&self) -> &Realm {
        &self.realm
    }

    /// `CreateRealm()` (ECMA-262 9.3.1): a new realm with its own global object
    /// and ECMAScript intrinsics. It shares this runtime's heap, so objects can
    /// pass between realms, and it has no browser globals. Enter it with
    /// [`Self::with_realm`] to run code in it.
    ///
    /// # Panics
    ///
    /// The ECMAScript built-ins are a fixed script that installs in any fresh
    /// realm, so a failure there is a bug in the runtime.
    pub fn create_realm(&mut self, dom: &mut Dom) -> RealmId {
        let owner = self.nested_module_owner(self.current_realm());
        let realm = self.realm.create_realm();
        let mut context = BrowsingContextRecord::own(
            None,
            Url::parse("about:blank").expect("constant URL"),
            None,
        );
        if let Some(owner) = owner {
            context.base = self.contexts[owner.0].base.clone();
            context.origin.clone_from(&self.contexts[owner.0].origin);
            context.module_scope_owner = Some(owner);
        }
        self.push_realm_state(context);
        self.with_realm(realm, |runtime| {
            runtime.run_self_hosted(dom, INTRINSICS_PRELUDE_SOURCE)
        })
        .expect("the ECMAScript built-ins install in a fresh realm");
        realm
    }

    /// Adds the per-realm tables for a realm that was just created.
    fn push_realm_state(&mut self, context: BrowsingContextRecord) {
        self.global_bindings
            .push(types::GlobalBindingMap::default());
        self.modules.push(BTreeMap::new());
        self.window_event_handlers.push(BTreeMap::new());
        self.body_load_content.push(None);
        self.contexts.push(context);
        self.legacy_regexp
            .push(crate::runtime::builtins::regexp::LegacyRegExpState::default());
    }

    /// Runs `body` with `realm` as the current realm, the realm of the running
    /// execution context, and restores the previous current realm afterwards.
    pub fn with_realm<T>(&mut self, realm: RealmId, body: impl FnOnce(&mut Self) -> T) -> T {
        let previous = self.realm.enter_realm(realm);
        let result = body(self);
        self.realm.enter_realm(previous);
        result
    }

    /// The realm the running execution context uses.
    #[must_use]
    pub fn current_realm(&self) -> RealmId {
        self.realm.current_realm()
    }

    /// The global lexical declarations of the current realm.
    fn global_bindings(&self) -> &types::GlobalBindingMap {
        &self.global_bindings[self.realm.current_realm().0]
    }

    fn global_bindings_mut(&mut self) -> &mut types::GlobalBindingMap {
        let realm = self.realm.current_realm().0;
        &mut self.global_bindings[realm]
    }

    /// Runs a compiled script in the current realm from inside a host function
    /// that a running script called. Unlike [`Self::execute_compiled`] it keeps
    /// the caller's scopes and does not collect garbage, since the caller is
    /// still executing.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::execute_compiled`].
    pub fn execute_nested(
        &mut self,
        dom: &mut Dom,
        script: &super::CompiledScript,
    ) -> Result<ScriptOutcome, JsError> {
        let from_revision = dom.revision();
        let suspended = self.suspend_scopes();
        let environment = std::mem::take(&mut self.environment);
        let outcome =
            self.run_compiled_script(dom, &script.statements, script.is_strict(), from_revision);
        self.environment = environment;
        self.resume_scopes(suspended);
        outcome
    }

    /// Interpreter steps consumed by the script currently running (or the last
    /// one that finished). Embedders use it as a progress signal for a long
    /// bundle, where the first-failure position alone says nothing about how
    /// much of the file actually executed.
    #[must_use]
    pub fn steps_consumed(&self) -> usize {
        self.limits
            .max_execution_steps
            .saturating_sub(self.steps_remaining)
    }

    /// Drain callbacks registered through `queueMicrotask()` in FIFO order.
    /// The embedding page owns scheduling; the runtime only retains callable
    /// identities from this realm.
    /// Diagnostics: active call frame labels, innermost last.
    #[doc(hidden)]
    #[must_use]
    pub fn debug_call_stack(&self) -> Vec<String> {
        self.call_stack
            .iter()
            .map(|frame| self.frame_label(frame))
            .collect()
    }

    /// Render one active frame's label. A user function frame stores only its
    /// code index during the call, so names, the anonymous fallback and the
    /// source-offset diagnostic suffix are built here, on the error path.
    fn frame_label(&self, frame: &CallFrame) -> String {
        match frame {
            CallFrame::Function(index) => {
                let Some(function) = self.functions.get(*index) else {
                    return format!("<unknown function #{index}>");
                };
                let label = function
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("<anonymous fn #{index}>"));
                // Diagnostic: append the body source offset and the defining
                // script so offline stack traces map back to minified bundle
                // positions (RENDER_JS_FRAME_OFFSETS=1).
                match function.body.first().and_then(eval::statement_offset) {
                    Some(offset) if Self::frame_offsets_enabled() => match &function.source_name {
                        Some(source) => format!("{label}@{offset} [{source}]"),
                        None => format!("{label}@{offset}"),
                    },
                    _ => label,
                }
            }
            CallFrame::Label(label) => label.to_string(),
            CallFrame::Native(function) => format!("{function:?}"),
        }
    }

    /// Innermost-first `    at <frame>` lines for `Error.prototype.stack`.
    pub(super) fn stack_frame_lines(&self) -> String {
        let mut lines = String::new();
        for frame in self.call_stack.iter().rev() {
            lines.push_str("\n    at ");
            lines.push_str(&self.frame_label(frame));
        }
        lines
    }

    /// Render the innermost `limit` frames for compact error trails.
    pub(super) fn call_frame_trail(&self, limit: usize) -> String {
        let names = self
            .call_stack
            .iter()
            .rev()
            .take(limit)
            .map(|frame| self.frame_label(frame))
            .collect::<Vec<_>>();
        names.iter().rev().cloned().collect::<Vec<_>>().join(" <- ")
    }

    /// Allocate a fresh unique symbol; runtime symbols start above the
    /// well-known id range so identity never collides with bootstrap.
    pub(super) fn create_symbol(&mut self, description: Option<JsString>) -> JsSymbol {
        self.next_symbol_id += 1;
        JsSymbol::new(self.next_symbol_id, description)
    }

    /// `Symbol.for(key)`: return the registered symbol or register a new one.
    pub(super) fn symbol_for(&mut self, key: JsString) -> JsSymbol {
        // The registry is keyed by the property-key form, so two strings share a
        // symbol exactly when they have the same code units.
        let registry_key = key.to_key();
        if let Some(id) = self.global_symbol_registry.get(&registry_key) {
            return JsSymbol::new(*id, Some(key));
        }
        self.next_symbol_id += 1;
        let id = self.next_symbol_id;
        self.global_symbol_registry.insert(registry_key, id);
        JsSymbol::new(id, Some(key))
    }

    /// Construct a standard error instance from a global constructor, the
    /// shared path for thrown-error synthesis and depth-limit `RangeError`s.
    pub(super) fn construct_standard_error(
        &mut self,
        kind: ErrorKind,
        message: &str,
    ) -> Result<JsValue, JsError> {
        let Some(JsValue::Object(constructor)) = self.realm.global(kind.name()) else {
            return Err(JsError::resource(message.to_owned()));
        };
        match self.error_instance_for(constructor, Some(message)) {
            Ok(instance) => Ok(JsValue::Object(instance)),
            Err(_) => Err(JsError::resource(message.to_owned())),
        }
    }

    /// Set the embedding agent's `CanBlock` flag. Browsers leave it false on
    /// the UI thread; an independent worker/shell agent can opt in.
    pub fn set_agent_can_suspend(&mut self, enabled: bool) {
        self.agent_can_suspend = enabled;
    }

    /// An independent agent may be terminated by its embedding. This handle
    /// lets a blocking Atomics.wait leave promptly and unregister its waiter.
    pub fn set_agent_stop(&mut self, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.agent_stop = Some(stop);
    }

    /// A suspended asynchronous atomic waiter may need an event-loop checkpoint
    /// when another agent notifies it.
    #[must_use]
    pub fn has_pending_atomics_waiters(&self) -> bool {
        !self.atomics_waiters.is_empty()
    }

    /// Invoke a callback as a nested host operation, preserving the current
    /// running execution context.
    ///
    /// # Errors
    /// Returns the callback's uncaught exception or a `TypeError` if it is not callable.
    pub fn call_host_callback(
        &mut self,
        dom: &mut Dom,
        callback: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let JsValue::Object(callback) = callback else {
            return Err(JsError::type_error("host callback must be callable"));
        };
        self.call(dom, *callback, arguments)
    }

    /// Observe an async host callback's promise using the actual Promise
    /// reaction queue. Rejections cannot disappear merely because the original
    /// invocation returned a Promise rather than throwing synchronously.
    ///
    /// # Errors
    /// Returns an error if the promise reaction cannot be registered.
    pub fn observe_host_callback_rejection(
        &mut self,
        value: &JsValue,
        on_rejected: HostFunction,
    ) -> Result<(), JsError> {
        let JsValue::Object(object) = value else {
            return Ok(());
        };
        let Some(ObjectHost::Promise(index)) = self.realm.host(*object) else {
            return Ok(());
        };
        let host = self.host_functions.len();
        self.host_functions.push(on_rejected);
        let handler = self.realm.native_object(NativeFunction::Host(host));
        self.perform_then(index, None, Some(handler), None)
    }

    /// Embedder-visible ES `ToString` conversion.
    ///
    /// # Errors
    /// Returns an exception raised by conversion or user-defined coercion.
    pub fn host_to_string(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<crate::JsString, JsError> {
        self.to_string_value(dom, value)
    }

    /// Embedder-visible ES `ToNumber` conversion.
    ///
    /// # Errors
    /// Returns an exception raised by conversion or user-defined coercion.
    pub fn host_to_number(&mut self, dom: &mut Dom, value: &JsValue) -> Result<f64, JsError> {
        self.to_number_value(dom, value)
    }

    pub fn take_pending_microtasks(&mut self) -> Vec<JsMicrotask> {
        self.poll_atomics_waiters();
        if self.microtask_cursor > 0 {
            self.pending_microtasks.drain(..self.microtask_cursor);
            self.microtask_cursor = 0;
        }
        std::mem::take(&mut self.pending_microtasks)
    }

    /// Only documents that have queued media work need to trace jobs on the
    /// media task source, including events that survive a detach.
    #[must_use]
    pub const fn uses_media_source_tasks(&self) -> bool {
        self.media_tasks_active
    }

    /// A pending MSE job requires a media task wake, even on an idle page.
    #[must_use]
    pub fn has_pending_media_jobs(&self) -> bool {
        self.pending_microtasks[self.microtask_cursor..]
            .iter()
            .any(JsMicrotask::is_media_source_task)
    }

    /// Return unqueued runtime jobs after the embedding reaches its bounded
    /// task queue capacity, preserving FIFO order and collector reachability.
    pub fn restore_pending_jobs(&mut self, mut jobs: Vec<JsMicrotask>) {
        jobs.extend(self.take_pending_microtasks());
        self.pending_microtasks = jobs;
    }

    /// Remove the next queued microtask. The remaining ones stay in the
    /// runtime queue — and therefore stay reachable — while the returned task
    /// runs, so a collection inside one callback cannot sweep the others.
    pub fn take_next_microtask(&mut self) -> Option<JsMicrotask> {
        self.poll_atomics_waiters();
        let task = self
            .pending_microtasks
            .get(self.microtask_cursor)
            .cloned()?;
        self.microtask_cursor += 1;
        if self.microtask_cursor >= self.pending_microtasks.len() {
            self.pending_microtasks.clear();
            self.microtask_cursor = 0;
        }
        Some(task)
    }

    /// Replace the roots for microtasks the embedding has moved out of the
    /// runtime (the page event loop). The embedding calls this after queueing
    /// and before each runnable, so a collection during one task cannot sweep
    /// callbacks of the tasks queued behind it.
    pub fn set_external_microtask_roots<'a>(
        &mut self,
        microtasks: impl Iterator<Item = &'a JsMicrotask>,
    ) {
        self.external_microtask_roots.clear();
        for microtask in microtasks {
            microtask.collect_object_roots(&mut self.external_microtask_roots);
        }
    }

    /// Drain timer scheduling requests emitted by script since the last call.
    /// Session-history changes script requested since the last call, in order.
    pub fn take_pending_history_requests(&mut self) -> Vec<HistoryRequest> {
        std::mem::take(&mut self.pending_history_requests)
    }

    /// The URL the document reports as its location, if the location host is
    /// available.
    fn document_location_url(&self) -> Option<Url> {
        match self.realm.global("location") {
            Some(JsValue::Object(object)) => match self.realm.host(object) {
                Some(ObjectHost::Location(url)) => Some(url.as_ref().clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// `history.pushState` and `history.replaceState`: same-origin only, as the
    /// HTML standard requires (a different origin is a `SecurityError`). The
    /// location and `history.state` change at once; the shell applies the entry.
    pub(crate) fn history_state_change(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
        replace: bool,
    ) -> Result<JsValue, JsError> {
        use builtins::dom_exception::DomExceptionName;
        let state = required_argument(arguments, 0, "History")?;
        let _title = self.to_string_value(dom, required_argument(arguments, 1, "History")?)?;
        let target = match arguments.get(2) {
            None | Some(JsValue::Null | JsValue::Undefined) => None,
            Some(value) => Some(self.to_string_value(dom, value)?.to_lossy()),
        };
        let current = self
            .document_location_url()
            .ok_or_else(|| JsError::dom("the document has no location to change"))?;
        let url = match target.filter(|text| !text.is_empty()) {
            None => current.clone(),
            Some(value) => self
                .reflection_base(dom)
                .unwrap_or_else(|| current.clone())
                .join(&value)
                .map_err(|error| {
                    self.dom_exception(
                        DomExceptionName::Security,
                        format!("SecurityError: invalid history URL: {error}"),
                    )
                })?,
        };
        if !same_history_origin(&url, &current)
            || url.username() != current.username()
            || url.password() != current.password()
        {
            return Err(self.dom_exception(
                DomExceptionName::Security,
                "SecurityError: history cannot change the document to another origin".to_owned(),
            ));
        }
        let state = self.structured_clone_value(state, &mut BTreeMap::new())?;
        let serialized = self.json_text_of(dom, &state)?;
        if let Some(JsValue::Object(history)) = self.realm.global("history") {
            self.realm.set_property(history, "state".to_owned(), state);
        }
        self.realm.set_location_url(url.clone());
        self.reflection_base_cache = None;
        if !replace {
            self.history_index = self.history_index.saturating_add(1);
            self.set_history_length(self.history_index.saturating_add(1));
        }
        let url = url.to_string();
        self.pending_history_requests.push(if replace {
            HistoryRequest::Replace {
                url,
                state: serialized,
            }
        } else {
            HistoryRequest::Push {
                url,
                state: serialized,
            }
        });
        Ok(JsValue::Undefined)
    }

    /// Install the serialized state before running a restored document's scripts.
    ///
    /// # Errors
    /// Returns an error for malformed stored JSON.
    pub fn restore_history_state(&mut self, state: Option<&str>) -> Result<JsValue, JsError> {
        let state = match state {
            Some(text) => self.json_value_of_text(text)?,
            None => JsValue::Null,
        };
        if let Some(JsValue::Object(history)) = self.realm.global("history") {
            self.realm
                .set_property(history, "state".to_owned(), state.clone());
        }
        Ok(state)
    }

    /// Applies a same-document session-history traversal: the location becomes
    /// `url`, `history.state` becomes the parsed `state`, and `popstate` fires at
    /// the window. Nothing reloads, so script state survives. Returns whether
    /// the event was not canceled.
    ///
    /// # Errors
    ///
    /// Returns the typed error of a handler that throws, or of a `state` text
    /// that is not JSON.
    pub fn traverse_history(
        &mut self,
        dom: &mut Dom,
        url: &Url,
        state: Option<&str>,
    ) -> Result<bool, JsError> {
        let state = self.restore_history_state(state)?;
        self.realm.set_location_url(url.clone());
        self.reflection_base_cache = None;
        let document = dom.document();
        self.dispatch_dom_event(
            dom,
            document,
            "popstate",
            false,
            false,
            false,
            &[("state", state)],
        )
    }

    /// Synchronize the cursor so a synchronous push drops the forward branch.
    pub fn set_history_position(&mut self, index: usize, length: usize) {
        self.set_history_length(length);
        self.history_index = index.min(length.saturating_sub(1));
    }

    /// Set history length for a document at the end of the session list.
    pub fn set_history_length(&mut self, length: usize) {
        self.history_index = length.saturating_sub(1);
        let length = f64::from(u32::try_from(length).unwrap_or(u32::MAX));
        if let Some(JsValue::Object(history)) = self.realm.global("history") {
            self.realm
                .set_property(history, "length".to_owned(), JsValue::Number(length));
        }
    }

    /// The state `document.readyState` reports.
    #[must_use]
    pub fn document_ready_state(&self) -> DocumentReadyState {
        self.ready_state_in_realm(self.current_realm())
    }

    fn ready_state_in_realm(&self, realm: RealmId) -> DocumentReadyState {
        if realm == RealmId::default() {
            self.ready_state
        } else {
            self.contexts[realm.0].ready_state
        }
    }

    fn ready_state_of_document(&self, document: NodeId) -> DocumentReadyState {
        self.realm_of_document(document)
            .map_or(DocumentReadyState::Complete, |realm| {
                self.ready_state_in_realm(realm)
            })
    }

    /// Set the state `document.readyState` reports. The embedding calls this
    /// before it queues the matching lifecycle event, so a handler sees the
    /// state the event announces.
    pub fn set_document_ready_state(&mut self, state: DocumentReadyState) {
        let realm = self.current_realm();
        if realm == RealmId::default() {
            self.ready_state = state;
        } else {
            self.contexts[realm.0].ready_state = state;
        }
    }

    pub fn take_pending_timer_requests(&mut self) -> Vec<TimerRequest> {
        std::mem::take(&mut self.pending_timer_requests)
    }

    /// Drain buffered `console.*` output since the last call, oldest first.
    pub fn take_console_messages(&mut self) -> Vec<ConsoleMessage> {
        std::mem::take(&mut self.console_messages)
    }

    /// Drain script-requested navigations (`location.assign`, `replace`, or
    /// `href` writes) since the last call. The embedding performs the load.
    pub fn take_pending_navigations(&mut self) -> Vec<NavigationRequest> {
        std::mem::take(&mut self.pending_navigations)
    }

    /// The native shell drains this separately from same-document requests.
    pub fn take_requested_tab(&mut self) -> Option<Url> {
        self.requested_tab.take()
    }

    /// Drain scroll positions requested by script (`window.scrollTo`/
    /// `scrollBy`/`scroll` and `element.scrollIntoView()`). Coordinates are
    /// absolute document-space CSS pixels.
    pub fn take_pending_scroll_requests(&mut self) -> Vec<ScrollRequest> {
        std::mem::take(&mut self.pending_scroll_requests)
    }

    /// Drain form submissions requested by `form.submit()` or
    /// `form.requestSubmit()` since the last call. The embedding resolves the
    /// action URL and collects the successful controls.
    pub fn take_pending_form_submissions(&mut self) -> Vec<FormSubmissionRequest> {
        std::mem::take(&mut self.pending_form_submissions)
    }

    /// Drain network transfers queued by `fetch()`/`XMLHttpRequest` since the
    /// last call. The embedding executes each request on its transport and
    /// completes it by id through [`Self::settle_fetch`].
    /// Serialize the JS-visible cookie jar as `document.cookie` does.
    pub(super) fn js_cookie_jar_serialize(&self) -> String {
        self.js_cookie_jar
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Store one cookie from a `document.cookie` assignment. The browser's
    /// HTTP jar is updated separately: the raw assignment is queued for the
    /// embedding, because attributes (`Path`, `Domain`, `Max-Age`) belong to
    /// the jar, not to the JS-visible name/value map.
    pub(super) fn js_cookie_store(&mut self, assignment: &str) {
        let Some((name, value)) = assignment.split_once('=') else {
            return;
        };
        let name = name.trim().to_owned();
        // Attribute suffixes (`; Path=/`, `; Secure`, etc.) are stripped.
        let value = value.split(';').next().unwrap_or("").trim().to_owned();
        if value.is_empty() {
            self.js_cookie_jar.remove(&name);
        } else {
            self.js_cookie_jar.insert(name, value);
        }
        self.pending_cookie_writes.push(assignment.to_owned());
    }

    /// Replace the JS-visible cookie jar with the cookies applicable to the
    /// document (`document.cookie` reads the embedding's HTTP jar).
    pub fn set_document_cookies(&mut self, serialized: &str) {
        self.js_cookie_jar.clear();
        for pair in serialized.split(';') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            self.js_cookie_jar
                .insert(name.to_owned(), value.trim().to_owned());
        }
    }

    /// Raw `document.cookie` assignments since the last call, for the
    /// embedding's HTTP cookie jar.
    pub fn take_pending_cookie_writes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_cookie_writes)
    }

    /// Whether any `fetch()`/XHR transfer is still queued for the
    /// embedding, used to keep the event loop polling.
    #[must_use]
    pub fn pending_fetch_queue_empty(&self) -> bool {
        self.pending_fetch_requests.is_empty()
    }

    pub fn take_pending_fetch_requests(&mut self) -> Vec<PendingFetch> {
        std::mem::take(&mut self.pending_fetch_requests)
    }

    /// Complete one queued network transfer previously drained from
    /// [`Self::take_pending_fetch_requests`].
    ///
    /// Unknown ids are ignored silently: the page may have navigated between
    /// queueing and settling. A success resolves the `fetch()` promise with a
    /// `Response` or completes the `XMLHttpRequest` (readyState 4, status,
    /// `responseText`, then `readystatechange`/`load` callbacks at the next
    /// microtask checkpoint); a failure rejects the promise with a
    /// `TypeError` or fires the `readystatechange`/`error` callbacks.
    pub fn settle_fetch(&mut self, dom: &mut Dom, id: u64, outcome: Result<FetchOutcome, String>) {
        if let Some(resource) = self.pending_nested_fetches.remove(&id) {
            self.settle_nested_fetch(dom, id, resource, outcome);
            return;
        }
        // A worker script is fetched through the same transfer queue as
        // `fetch()`, but its response starts a realm rather than settling a
        // promise or XHR object.
        if let Some(worker) = self.pending_worker_scripts.remove(&id) {
            self.pending_fetch_targets.remove(&id);
            self.settle_worker_script_fetch(dom, worker, outcome);
            return;
        }
        let promise_index = self.pending_fetch_promises.remove(&id);
        let Some(target) = self.pending_fetch_targets.remove(&id) else {
            return;
        };
        // A fetch made by a worker settles its promise/response in the worker's
        // realm, not in whichever realm the embedding polled from.
        let realm = self.realm.object_realm(target);
        let previous_realm = self.realm.enter_realm(realm);
        // Once detached from pending_fetch_targets neither an XHR nor the
        // fetch promise need be reachable from script. Decoding JSON, building
        // the Response or reading a custom `then` accessor can collect.
        self.with_transient_roots(&[target], |runtime| {
            match (runtime.realm.host_ref(target), promise_index) {
                (Some(ObjectHost::Promise(_)), Some(index)) => match outcome {
                    Ok(outcome) => {
                        let settled = runtime.build_response_value(outcome).and_then(|response| {
                            runtime.with_transient_roots(&[response], |runtime| {
                                runtime.resolve_promise_with(dom, index, &JsValue::Object(response))
                            })
                        });
                        if let Err(error) = settled {
                            let reason = runtime.error_value(&error);
                            runtime.reject_promise(index, &reason);
                        }
                    }
                    Err(message) => {
                        let reason = runtime
                            .construct_standard_error(ErrorKind::TypeError, &message)
                            .unwrap_or_else(|_| JsValue::String(message.into()));
                        runtime.reject_promise(index, &reason);
                    }
                },
                (Some(ObjectHost::XmlHttpRequest(_)), _) => {
                    runtime.complete_xml_http_request(target, outcome);
                }
                _ => {}
            }
        });
        self.realm.enter_realm(previous_realm);
    }

    /// Install border-box geometry captured from the latest layout pass. Keys
    /// are DOM node ids as produced by `NodeId::as_u64`.
    pub fn install_element_geometry(&mut self, geometry: BTreeMap<u64, ElementRect>) {
        self.element_geometry = geometry;
        self.element_metrics.clear();
        self.invalidate_element_geometry();
        self.queue_intersection_observers();
        self.queue_resize_observers();
    }

    /// Install/reconfigure the embedding's synchronous geometry resolver.
    pub fn install_geometry_host(&mut self, host: Box<dyn GeometryHost>) {
        self.geometry_host = Some(host);
        self.invalidate_element_geometry();
    }

    /// Invalidate style and layout for non-DOM changes such as loaded CSS or fonts.
    pub fn invalidate_element_geometry(&mut self) {
        self.computed_styles_invalidated = true;
        self.element_geometry_revision = None;
        self.viewport_geometry_projection = None;
        self.projected_geometry = None;
    }

    /// Publish the exact metrics from a committed layout revision.
    pub fn install_element_metrics(
        &mut self,
        revision: DomRevision,
        metrics: BTreeMap<u64, ElementMetrics>,
    ) {
        self.install_element_metrics_with_projection(revision, metrics, None);
    }

    /// Publish a matching immutable projection for only viewport-relative geometry reads.
    pub fn install_element_metrics_with_projection(
        &mut self,
        revision: DomRevision,
        metrics: BTreeMap<u64, ElementMetrics>,
        projection: Option<std::sync::Arc<dyn ViewportGeometryProjection>>,
    ) {
        self.replace_element_metrics(revision, metrics, projection);
        self.queue_intersection_observers();
        self.queue_resize_observers();
    }

    fn replace_element_metrics(
        &mut self,
        revision: DomRevision,
        metrics: BTreeMap<u64, ElementMetrics>,
        projection: Option<std::sync::Arc<dyn ViewportGeometryProjection>>,
    ) {
        self.element_geometry = metrics
            .iter()
            .map(|(&node, metrics)| (node, metrics.border))
            .collect();
        self.element_metrics = metrics;
        self.reconcile_element_scroll();
        self.element_geometry_revision = Some(revision);
        self.viewport_geometry_projection = projection;
        self.projected_geometry = None;
    }

    /// A scroll changes placement, not layout. Resolve only the affected boxes
    /// on demand, once per exact viewport origin for this published revision.
    fn projected_element_metrics(&mut self, node: NodeId) -> Option<&ElementMetrics> {
        let projection = self.viewport_geometry_projection.as_ref()?;
        let key = (self.viewport.x.to_bits(), self.viewport.y.to_bits());
        if self
            .projected_geometry
            .as_ref()
            .is_none_or(|cached| cached.origin != key)
        {
            self.projected_geometry = Some(ProjectedGeometryCache {
                origin: key,
                metrics: projection
                    .project_with_scroll(self.viewport, &self.element_scroll_offsets),
            });
        }
        self.projected_geometry
            .as_ref()?
            .metrics
            .get(&node.as_u64())
    }

    /// A clean geometry read is just a revision comparison. Forced layout
    /// refreshes the entire snapshot once for the current DOM revision.
    fn ensure_element_geometry(&mut self, dom: &Dom) {
        let revision = dom.revision();
        if let Some(previous) = self.element_geometry_revision {
            if previous == revision {
                return;
            }
            // A detached subtree has no boxes. Reuse only a matching style
            // and geometry pair, preserving scroll projections as well.
            if !self.computed_styles_invalidated
                && (self.computed_styles_revision == previous
                    || self.computed_styles_revision == revision)
                && dom.only_detached_mutations_since(previous)
            {
                self.element_geometry_revision = Some(revision);
                self.computed_styles_revision = revision;
                return;
            }
        }
        self.viewport_geometry_projection = None;
        self.projected_geometry = None;
        if let Some(host) = self.geometry_host.as_mut() {
            let snapshot = host.layout(dom, self.viewport, self.device_pixel_ratio);
            self.replace_element_metrics(revision, snapshot.metrics, snapshot.projection);
            // Both maps come from the same forced style+layout snapshot. An
            // offsetParent read must not combine fresh boxes with stale styles.
            self.computed_styles = snapshot.styles;
            self.computed_styles_revision = revision;
            self.computed_styles_invalidated = false;
        }
    }

    /// CSSOM declarations are live. A dirty style-only read refreshes the
    /// shared cascade once, without enabling a stale geometry snapshot or
    /// forcing layout when the embedding provides the style-only path.
    fn ensure_computed_styles(&mut self, dom: &Dom) {
        let revision = dom.revision();
        if !self.computed_styles_invalidated {
            if self.computed_styles_revision == revision {
                return;
            }
            if dom.only_detached_mutations_since(self.computed_styles_revision) {
                self.computed_styles_revision = revision;
                return;
            }
        }
        let Some(host) = self.geometry_host.as_mut() else {
            return;
        };
        if let Some(styles) = host.styles(dom, self.viewport, self.device_pixel_ratio) {
            self.computed_styles = styles;
            self.computed_styles_revision = revision;
            self.computed_styles_invalidated = false;
        } else {
            // A legacy host exposes only its exact full snapshot.
            self.element_geometry_revision = None;
            self.ensure_element_geometry(dom);
        }
    }

    /// Install the computed styles of the document as of `revision`.
    ///
    /// `Window.getComputedStyle` reads this map. The entries are the cascade's
    /// computed values (what CSSOM calls computed values, not layout's used
    /// values), including generated `::before`/`::after` styles keyed by
    /// [`render_css::pseudo::style_source`]. Replacing the map is how a
    /// committed render makes its new values visible to later script turns.
    ///
    /// A page that has not rendered yet, and an element created after the
    /// snapshot, have no entry and fall back to inline declarations and the
    /// property registry's initial values.
    pub fn install_computed_styles(
        &mut self,
        revision: DomRevision,
        styles: &BTreeMap<NodeId, ComputedStyle>,
    ) {
        self.computed_styles.clone_from(styles);
        self.computed_styles_revision = revision;
        self.computed_styles_invalidated = false;
    }

    /// Drop the computed-style snapshot, restoring the inline/initial fallback
    /// used before a document's first render.
    pub fn clear_computed_styles(&mut self) {
        self.computed_styles.clear();
        *self.inline_cssom_cache.get_mut() = None;
        self.computed_styles_revision = DomRevision::default();
        self.computed_styles_invalidated = true;
    }

    /// The DOM revision the installed computed-style snapshot was computed
    /// from. Useful to an embedding that wants to report staleness.
    #[must_use]
    pub const fn computed_styles_revision(&self) -> DomRevision {
        self.computed_styles_revision
    }

    /// Publish the current CSS viewport and document scroll position.
    pub fn install_viewport(&mut self, width: f32, height: f32, scroll_x: f32, scroll_y: f32) {
        if self.viewport.width.to_bits() != width.max(0.0).to_bits()
            || self.viewport.height.to_bits() != height.max(0.0).to_bits()
        {
            self.invalidate_element_geometry();
        }
        self.viewport = ElementRect {
            x: scroll_x.max(0.0),
            y: scroll_y.max(0.0),
            width: width.max(0.0),
            height: height.max(0.0),
        };
        self.queue_intersection_observers();
        // A `MediaQueryList` is a *subscription* to the viewport, so the same
        // call that tells intersection observers where the viewport is has to
        // tell a `MediaQueryList` whether it still matches. Without this a
        // `matchMedia` would be correct once and then never again, which is the
        // failure this project treats as worst: a global that exists, looks
        // right, and is silently wrong for the case that matters.
        self.queue_media_query_list_changes();
    }

    /// Publish the native window's device pixel ratio.
    ///
    /// CSS pixels remain the unit of every other geometry value; scripts use
    /// this ratio only when they choose a raster resource (for example a
    /// `srcset` candidate) or report density to a server.
    pub fn install_device_pixel_ratio(&mut self, ratio: f64) {
        if ratio.is_finite() && ratio > 0.0 {
            if self.device_pixel_ratio.to_bits() != ratio.to_bits() {
                self.invalidate_element_geometry();
            }
            self.device_pixel_ratio = ratio;
        }
    }

    /// Whether at least one timer is still registered from script. Intervals
    /// keep this true until cancelled; timeouts only until they fire.
    #[must_use]
    pub fn has_active_timers(&self) -> bool {
        !self.timers.is_empty()
    }

    /// Fire a scheduled timer callback.
    ///
    /// Returns `Some(delay)` when the caller must re-arm an interval with that
    /// period, and `None` otherwise (unknown id, timeout, or animation frame).
    ///
    /// # Errors
    ///
    /// Propagates errors thrown inside the callback, except promise rejections
    /// which stay contained like in ordinary microtask execution.
    pub fn fire_timer(&mut self, dom: &mut Dom, id: u64) -> Result<Option<f64>, JsError> {
        let (next_period, outcome) = self.fire_timer_reporting(dom, id);
        outcome.map(|()| next_period)
    }

    /// Runs one timer callback. Returns the period of the next run, if the timer
    /// repeats, together with the callback's outcome, and the two are
    /// independent: an interval keeps repeating when its callback throws
    /// (HTML 8.6), so the embedding must reschedule from the first value and
    /// report the second. A callback that cancelled its own interval gets no
    /// next run.
    ///
    /// An exception that escapes the handler is reported as an uncaught
    /// exception (HTML 8.1.8.2, "report the exception") before this returns, so
    /// the realm's `error` event runs for both the function and the string
    /// form: the window's for a page timer, the owning `Worker` object's for a
    /// worker timer.
    pub fn fire_timer_reporting(
        &mut self,
        dom: &mut Dom,
        id: u64,
    ) -> (Option<f64>, Result<(), JsError>) {
        // Collect while the queue still roots the callback, its arguments
        // and any structured data carried by an internal task.
        self.collect_garbage_if_due();
        if let Some(task) = self.internal_tasks.remove(&id) {
            self.steps_remaining = self.limits.max_execution_steps;
            self.calls_active = 0;
            self.dom_nodes_created = 0;
            self.environment.clear();
            return (None, self.run_internal_task(dom, task));
        }
        let Some(entry) = self.timers.get(&id).cloned() else {
            return (None, Ok(()));
        };
        if entry.kind != TimerKind::Interval {
            self.timers.remove(&id);
        }
        self.steps_remaining = self.limits.max_execution_steps;
        self.calls_active = 0;
        self.dom_nodes_created = 0;
        self.environment.clear();
        let previous_realm = self.realm.enter_realm(entry.realm);
        let outcome = match &entry.handler {
            TimerHandler::Callback(callback) => {
                let outcome = self.call(dom, *callback, &entry.arguments).map(|_| ());
                if let Err(error) = &outcome {
                    self.report_uncaught_error(dom, error);
                }
                outcome
            }
            // `execute` reports its own compile and runtime failures, exactly as
            // it does for any classic script, so nothing is reported twice.
            TimerHandler::Script(source) => self
                .with_realm(entry.realm, |runtime| runtime.execute(dom, source))
                .map(|_| ()),
        };
        self.realm.enter_realm(previous_realm);
        self.queue_mutation_deliveries(dom);
        self.sync_nested_contexts(dom);
        let repeats = entry.kind == TimerKind::Interval && self.timers.contains_key(&id);
        (repeats.then_some(entry.delay_ms), outcome)
    }

    /// Dispatch a trusted DOM event at `target` as if the user agent produced
    /// it, returning whether the default action remains enabled (`true` means
    /// no listener called `preventDefault()`).
    ///
    /// # Errors
    ///
    /// Propagates errors thrown inside listeners.
    #[allow(
        clippy::too_many_arguments,
        reason = "the event's init flags are separate booleans, as the Event constructor's dictionary lists them"
    )]
    pub fn dispatch_dom_event(
        &mut self,
        dom: &mut Dom,
        target: NodeId,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
        composed: bool,
        extra_properties: &[(&str, JsValue)],
    ) -> Result<bool, JsError> {
        self.ensure_prelude(dom);
        if event_type == "load" && self.realm_of_document(target) == Some(RealmId::default()) {
            // The actual browser embedding dispatches a native Document load
            // through this entry point, not through test-only helpers. Delay
            // it for current child frames using the same runtime path.
            self.steps_remaining = self.limits.max_execution_steps;
            self.calls_active = 0;
            self.dom_nodes_created = 0;
            self.environment.clear();
            self.dispatch_page_load(dom)?;
            self.queue_mutation_deliveries(dom);
            return Ok(true);
        }
        if (matches!(event_type, "load" | "DOMContentLoaded")
            || event_type == "readystatechange"
                && self.ready_state_of_document(target) != DocumentReadyState::Loading)
            && let Some(realm) = self.realm_of_document(target)
        {
            self.sync_body_load_content(dom, realm, false)?;
        }
        // Native input uses the appropriate interface and inherited
        // prototype, unlike a script's generic Event constructor.
        let interface = match event_type {
            "pointermove" | "pointerdown" | "pointerup" | "click" | "contextmenu" => "PointerEvent",
            "mousemove" | "mousedown" | "mouseup" | "dblclick" => "MouseEvent",
            _ => "Event",
        };
        if event_type == "click" && dom.is_disabled_form_control(target) {
            return Ok(false);
        }
        let event = self
            .create_event_object_of(interface, event_type, bubbles, cancelable, composed, true)?;
        if event_type == "click" {
            self.initialize_click_properties(event);
        }
        if interface != "Event" {
            self.realm.set_property(
                event,
                "view".to_owned(),
                JsValue::Object(self.realm.global_object()),
            );
        }
        for (name, value) in extra_properties {
            self.realm
                .set_property(event, (*name).to_owned(), value.clone());
        }
        self.steps_remaining = self.limits.max_execution_steps;
        self.calls_active = 0;
        self.dom_nodes_created = 0;
        self.environment.clear();
        let default_enabled = if event_type == "click" {
            self.can_open_tab = true;
            let result = self.dispatch_prepared_event(dom, target, event, event_type, bubbles);
            self.can_open_tab = false;
            result?
        } else if event_type == "load"
            && let Some(realm) = self.realm_of_document(target)
        {
            self.dispatch_prepared_page_load(dom, target, event, realm)?
        } else if event_type == "popstate"
            && let Some(realm) = self.realm_of_document(target)
        {
            self.dispatch_at_target(dom, types::Stop::Window(realm), event, event_type)?
        } else {
            self.dispatch_prepared_event(dom, target, event, event_type, bubbles)?
        };
        self.queue_mutation_deliveries(dom);
        Ok(default_enabled)
    }

    /// Invoke one callable retained by the embedding page.
    ///
    /// # Errors
    ///
    /// Returns the same typed runtime or resource-limit errors as an ordinary
    /// JavaScript call.
    pub fn invoke_microtask(
        &mut self,
        dom: &mut Dom,
        microtask: JsMicrotask,
    ) -> Result<JsValue, JsError> {
        self.last_escaped_error = None;
        self.steps_remaining = self.limits.max_execution_steps;
        self.calls_active = 0;
        self.dom_nodes_created = 0;
        self.environment.clear();
        // The task being invoked is no longer in the queue, so pin its own
        // objects for the duration of the run.
        let roots = self.transient_roots.len();
        microtask.collect_object_roots(&mut self.transient_roots);
        self.collect_garbage_if_due();
        let outcome = match microtask {
            JsMicrotask::Callback(callback) => self.call(dom, callback, &[]),
            JsMicrotask::IntersectionObserver(observer) => {
                self.notify_intersection_observer(dom, observer)
            }
            JsMicrotask::ResizeObserver(observer) => self.notify_resize_observer(dom, observer),
            JsMicrotask::MutationObserver(observer) => self.notify_mutation_observer(dom, observer),
            JsMicrotask::DialogClosed(dialog) => self
                .dispatch_dom_event(dom, dialog, "close", false, false, false, &[])
                .map(|_| JsValue::Undefined),
            JsMicrotask::MediaElementEvent(node, event_type) => self
                .dispatch_dom_event(dom, node, &event_type, false, false, false, &[])
                .map(|_| JsValue::Undefined),
            JsMicrotask::ObjectEvent(target, event_type) => self
                .fire_object_event(dom, target, &event_type)
                .map(|()| JsValue::Undefined),
            JsMicrotask::MediaSourceEvent(target, event_type) => self
                .dispatch_mse_event(dom, target, &event_type)
                .map(|()| JsValue::Undefined),
            JsMicrotask::MediaSourceVideoEvent(receiver, generation, event_type) => self
                .dispatch_video_task(dom, receiver, generation, &event_type)
                .map(|()| JsValue::Undefined),
            JsMicrotask::MediaSourcePlaying(receiver, generation) => self
                .notify_video_playing(dom, receiver, generation)
                .map(|()| JsValue::Undefined),
            JsMicrotask::MediaSourceAppend(buffer) => self
                .complete_mse_append(dom, buffer)
                .map(|()| JsValue::Undefined),
            JsMicrotask::MediaQueryListChange(list) => self.notify_media_query_list(dom, list),
            JsMicrotask::PromiseReaction {
                handler,
                argument,
                fulfilled,
                capability,
            } => self.run_promise_reaction(dom, handler, argument, fulfilled, capability),
        };
        self.transient_roots.truncate(roots);
        match outcome {
            Ok(value) => Ok(value),
            Err(error) => {
                self.remember_escaped_error(&error);
                // An exception escaping a microtask callback is an uncaught
                // runtime failure, so it fires the same window `error` event
                // a failing classic script does.
                if error.kind() != JsErrorKind::ResourceLimit {
                    self.report_uncaught_error(dom, &error);
                }
                self.remember_escaped_error(&error);
                Err(error)
            }
        }
    }

    /// Dispatch the window `error` event for one uncaught script failure.
    ///
    /// The event reuses the ordinary window dispatch path, so listeners
    /// registered through `window.addEventListener("error", ...)` observe the
    /// `{message, filename, lineno, colno, error}` payload real engines
    /// provide: the thrown value is surfaced as a real Error instance when
    /// one was thrown (or synthesized for typed host errors), and
    /// line/column come from the source position when known. Failures inside
    /// error listeners are swallowed so an error handler cannot recurse this
    /// path; resource-limit aborts carry no script value and dispatch
    /// nothing.
    fn report_uncaught_error(&mut self, dom: &mut Dom, error: &JsError) {
        if error.kind() == JsErrorKind::ResourceLimit {
            return;
        }
        // Reporting may be reentrant: a synthetic click or dispatchEvent
        // invokes a throwing listener while its caller is still executing.
        // The caller's lexical chain, recursion depth and resource budget
        // belong to that same turn; clearing/resetting them makes subsequent
        // caller-local reads fail and lets nested errors evade its limits.
        // A genuinely top-level failed task retains a fresh reporting budget.
        if self.calls_active == 0 && self.call_stack.is_empty() && self.environment.is_empty() {
            self.steps_remaining = self.limits.max_execution_steps;
            self.dom_nodes_created = 0;
        }
        // The thrown value is otherwise held only by the Rust error while
        // the reporting event allocates and may collect the heap.
        let roots = self.transient_roots.len();
        if let Some(JsValue::Object(object)) = error.thrown_value() {
            self.transient_roots.push(*object);
        }
        self.report_uncaught_error_inner(dom, error);
        self.transient_roots.truncate(roots);
    }

    fn report_uncaught_error_inner(&mut self, dom: &mut Dom, error: &JsError) {
        // A worker exception belongs to the page-side Worker object, not
        // the owning page's own uncaught exception.
        if self.report_worker_uncaught_error(dom, error) {
            return;
        }
        let prototype = self
            .realm
            .global("Event")
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            })
            .and_then(|constructor| {
                self.realm
                    .get_property(constructor, "prototype")
                    .and_then(|value| match value {
                        JsValue::Object(object) => Some(object),
                        _ => None,
                    })
            });
        if self.ensure_heap_capacity(1).is_err() {
            return;
        }
        let error_value = match error.thrown_value() {
            Some(value) => value.clone(),
            None => self
                .construct_standard_error(standard_error_kind(error.kind()), error.message())
                .unwrap_or(JsValue::Undefined),
        };
        let message = match &error_value {
            JsValue::Object(instance) => self
                .realm
                .get_property(*instance, "message")
                .map(|value| value.to_js_string())
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| (error.message().to_owned()).into()),
            _ => JsString::from(error.message()),
        };
        let event = self.realm.create_object(prototype);
        self.set_event_host(event, true);
        for (name, value) in [
            ("type", JsValue::String(("error".to_owned()).into())),
            ("bubbles", JsValue::Boolean(false)),
            ("cancelable", JsValue::Boolean(true)),
            ("target", JsValue::Null),
            ("currentTarget", JsValue::Null),
            ("message", JsValue::String(message)),
            (
                "filename",
                JsValue::String(
                    (self
                        .script_filename
                        .clone()
                        .unwrap_or_else(|| self.document_url_string()))
                    .into(),
                ),
            ),
            (
                "lineno",
                JsValue::Number(error.position().map_or(0.0, |(line, _)| line as f64)),
            ),
            (
                "colno",
                JsValue::Number(error.position().map_or(0.0, |(_, column)| column as f64)),
            ),
            ("error", error_value),
        ] {
            self.realm.set_property(event, name.to_owned(), value);
        }
        let window = types::Stop::Window(self.current_realm());
        self.pending_error_event = Some(event);
        let _ = self.dispatch_at_target(dom, window, event, "error");
    }

    /// The committed document URL, used as the `filename` field of window
    /// `error` events. Falls back to the empty string when the location host
    /// is unavailable.
    fn document_url_string(&self) -> String {
        match self.realm.global("location") {
            Some(JsValue::Object(object)) => match self.realm.host(object) {
                Some(ObjectHost::Location(url)) => url.to_string(),
                _ => String::new(),
            },
            _ => String::new(),
        }
    }

    /// Parse and run one script against the existing DOM arena.
    ///
    /// # Errors
    ///
    /// Returns a typed syntax/runtime/DOM/resource-limit error. Unsupported
    /// syntax is never silently ignored.
    pub fn execute(&mut self, dom: &mut Dom, source: &str) -> Result<ScriptOutcome, JsError> {
        self.execute_classic_with_phase(dom, source).0
    }

    /// Return the phase from the actual single compilation/execution, not
    /// from inspecting an exception string or recompiling a test separately.
    fn execute_classic_with_phase(
        &mut self,
        dom: &mut Dom,
        source: &str,
    ) -> (Result<ScriptOutcome, JsError>, Option<&'static str>) {
        self.last_escaped_error = None;
        self.ensure_prelude(dom);
        self.source_line_starts = build_line_starts(source);
        let script = match super::CompiledScript::compile(source, &self.limits) {
            Ok(script) => script,
            Err(error) => {
                let error = self.position_error(error);
                self.report_uncaught_error(dom, &error);
                return (Err(error), Some("parse"));
            }
        };
        let result = self.execute_compiled(dom, &script);
        let phase = result.is_err().then_some("runtime");
        (result, phase)
    }

    /// Parse and run one classic script that was read from `filename`.
    ///
    /// An uncaught error in the script reports `filename` as the error event's
    /// `filename`, which is the script's URL rather than the document's. That is the
    /// HTML "report the exception" rule for a script with a URL. The name applies to
    /// the script's own top-level code: a function it defines and that runs later
    /// reports the document, because the runtime does not record where a function
    /// was defined.
    ///
    /// # Errors
    ///
    /// The same as [`Self::execute`].
    pub fn execute_with_filename(
        &mut self,
        dom: &mut Dom,
        source: &str,
        filename: &str,
    ) -> Result<ScriptOutcome, JsError> {
        self.script_filename = Some(filename.to_owned());
        let outcome = self.execute(dom, source);
        self.script_filename = None;
        outcome
    }

    fn remember_escaped_error(&mut self, error: &JsError) {
        self.last_escaped_error = match error.thrown_value() {
            Some(JsValue::Object(object)) => Some(*object),
            _ => None,
        };
    }

    /// Inspect the actual constructor name of an exception that escaped a
    /// script, module, or microtask. This is an explicit host operation, not
    /// part of evaluating or throwing the exception: `constructor` and `name`
    /// are ordinary observable JavaScript property accesses.
    ///
    /// The exception returned by the latest execution remains rooted until
    /// the next execution. A non-object exception, an inaccessible name, or
    /// an embedding resource-limit abort has no constructor name.
    pub fn error_constructor_name(&mut self, dom: &mut Dom, error: &JsError) -> Option<String> {
        if error.kind() == JsErrorKind::ResourceLimit {
            return None;
        }
        // Inspection is a separate host operation with a fresh, bounded
        // read budget. Restore the completed task's budget afterwards.
        let previous_steps = self.steps_remaining;
        self.steps_remaining = self.limits.max_execution_steps;
        let name = match self.error_to_thrown_value(error) {
            Ok(JsValue::Object(object)) if self.realm.object(object).is_some() => self
                .with_transient_roots(&[object], |runtime| {
                    let JsValue::Object(constructor) =
                        runtime.get_member(dom, object, "constructor").ok()?
                    else {
                        return None;
                    };
                    if !runtime.is_constructor(constructor) {
                        return None;
                    }
                    runtime.with_transient_roots(&[constructor], |runtime| {
                        match runtime.get_member(dom, constructor, "name").ok()? {
                            JsValue::String(name) => Some(name.to_lossy()),
                            _ => None,
                        }
                    })
                }),
            _ => None,
        };
        self.steps_remaining = previous_steps;
        name
    }

    /// The `message` property of a thrown object, when it is a string.
    ///
    /// An embedder's diagnostic line can print this instead of the generic
    /// rendering of the error kind, and a call-site suffix added after the
    /// object was created is visible here while its captured stack is not.
    #[must_use]
    pub fn error_message(&self, value: &JsValue) -> Option<String> {
        let JsValue::Object(object) = value else {
            return None;
        };
        let message = self.realm.get_property(*object, "message")?;
        let JsValue::String(text) = message else {
            return None;
        };
        Some(text.to_lossy())
    }

    /// The `stack` text of a thrown object, when it has one.
    ///
    /// An embedder that reports an uncaught error to a log can print the
    /// call-site lines the engine captured when the error object was made.
    #[must_use]
    pub fn error_stack(&self, value: &JsValue) -> Option<String> {
        let JsValue::Object(object) = value else {
            return None;
        };
        let stack = self.realm.get_property(*object, "stack")?;
        let JsValue::String(text) = stack else {
            return None;
        };
        Some(text.to_lossy())
    }

    /// Defines `name` on `target` as a function that runs `host` when called. An
    /// embedder uses this for host-defined functions, such as the test262 host's
    /// `$262.detachArrayBuffer`.
    pub fn define_host_function(&mut self, target: ObjectId, name: &str, host: HostFunction) {
        let index = self.host_functions.len();
        self.host_functions.push(host);
        let function = self.realm.native_object(NativeFunction::Host(index));
        self.realm
            .set_property(target, name.to_owned(), JsValue::Object(function));
    }

    /// Runs one self-hosted built-ins script in the current realm, with its own
    /// execution budget. The caller's scopes are kept aside while it runs.
    fn run_self_hosted(&mut self, dom: &mut Dom, source: &str) -> Result<(), JsError> {
        let script = super::CompiledScript::compile(source, &self.limits)?;
        let saved_steps =
            std::mem::replace(&mut self.steps_remaining, self.limits.max_execution_steps);
        let from_revision = dom.revision();
        let suspended = self.suspend_scopes();
        let environment = std::mem::take(&mut self.environment);
        let outcome =
            self.run_compiled_script(dom, &script.statements, script.is_strict(), from_revision);
        self.environment = environment;
        self.resume_scopes(suspended);
        self.steps_remaining = saved_steps;
        outcome.map(|_| ())
    }

    /// Install the built-ins that are written in JavaScript (`prelude.js`).
    ///
    /// Engines commonly self-host the parts of the standard library that are
    /// simplest to state in the language itself; doing the same here keeps the
    /// Rust surface small. It runs once, lazily, before the first script, with
    /// its own execution budget, and never reports to `window.onerror`.
    pub(super) fn ensure_prelude(&mut self, dom: &mut Dom) {
        if self.prelude_installed {
            return;
        }
        self.prelude_installed = true;
        if let Err(error) = self.run_self_hosted(dom, INTRINSICS_PRELUDE_SOURCE) {
            self.prelude_error = Some(error);
        }
        thread_local! {
            // Parsing the prelude is most of its cost, and a thread's runtimes
            // can all run the same tree.
            static COMPILED: std::cell::RefCell<Option<std::rc::Rc<super::CompiledScript>>> =
                const { std::cell::RefCell::new(None) };
        }
        let compiled = COMPILED.with(|cell| {
            if let Some(script) = cell.borrow().as_ref() {
                return Ok(script.clone());
            }
            let script = std::rc::Rc::new(super::CompiledScript::compile(
                PRELUDE_SOURCE,
                &self.limits,
            )?);
            *cell.borrow_mut() = Some(script.clone());
            Ok(script)
        });
        let outcome = compiled.and_then(|script| {
            self.source_line_starts = build_line_starts(PRELUDE_SOURCE);
            self.steps_remaining = self.limits.max_execution_steps;
            self.calls_active = 0;
            self.environment.clear();
            let from_revision = dom.revision();
            self.run_compiled_script(dom, &script.statements, script.is_strict(), from_revision)
        });
        if let Err(error) = outcome {
            if std::env::var_os("RENDER_JS_TRACE").is_some() {
                eprintln!("[render-js prelude failed: {error}]");
            }
            self.prelude_error = Some(error);
        }
        if self.prelude_error.is_none()
            && let Err(error) = self.run_self_hosted(dom, INDEXEDDB_PRELUDE_SOURCE)
        {
            if std::env::var_os("RENDER_JS_TRACE").is_some() {
                eprintln!("[render-js IndexedDB prelude failed: {error}]");
            }
            self.prelude_error = Some(error);
        }
        if self.prelude_error.is_none()
            && let Err(error) = self.run_self_hosted(dom, WEB_ANIMATIONS_PRELUDE_SOURCE)
        {
            if std::env::var_os("RENDER_JS_TRACE").is_some() {
                eprintln!("[render-js Web Animations prelude failed: {error}]");
            }
            self.prelude_error = Some(error);
        }
    }

    /// The error the self-hosted prelude failed with, if any.
    #[must_use]
    pub fn prelude_error(&self) -> Option<&JsError> {
        self.prelude_error.as_ref()
    }

    /// Resolve an error's byte offset into a line/column pair using the
    /// source most recently executed in this runtime.
    fn position_error(&self, mut error: JsError) -> JsError {
        if error.position().is_none()
            && let Some(offset) = error.offset()
            && let Some(position) = resolve_position(&self.source_line_starts, offset)
        {
            error = error.at_position(position.0, position.1);
        }
        error
    }

    /// Run a previously compiled script in this runtime's Realm.
    ///
    /// # Errors
    ///
    /// Returns typed declaration-instantiation, runtime, DOM, or resource-limit
    /// errors. Every invocation receives a fresh execution budget while Realm
    /// globals and heap identity intentionally persist between classic scripts.
    pub fn execute_compiled(
        &mut self,
        dom: &mut Dom,
        script: &super::CompiledScript,
    ) -> Result<ScriptOutcome, JsError> {
        self.last_escaped_error = None;
        self.ensure_prelude(dom);
        self.numeric_vm_stats = numeric_vm::Stats::default();
        self.source_line_starts = build_line_starts(script.source());
        let from_revision = dom.revision();
        // Nothing from the previous script can still be held by an interpreter
        // frame, so its boxed-wrapper pins go before the collection runs.
        self.transient_roots.clear();
        // Classic scripts share one realm. Collect only when the heap has
        // actually grown past the collection threshold: a large stable live set
        // would otherwise pay a full mark-and-sweep for every later script.
        self.collect_garbage_if_due();
        self.steps_remaining = self.limits.max_execution_steps;
        self.calls_active = 0;
        self.dom_nodes_created = 0;
        self.environment.clear();
        self.sync_body_load_content(dom, self.current_realm(), true)?;
        // A script that knows its URL reports it in uncaught-error events and
        // in the frames of the errors it creates. A script without one keeps
        // the filename the caller established (and an inline script keeps the
        // document URL).
        let previous_filename = self.script_filename.clone();
        if let Some(name) = script.source_name() {
            self.script_filename = Some(name.to_owned());
        }
        let outcome =
            self.run_compiled_script(dom, &script.statements, script.is_strict(), from_revision);
        if let Err(error) = &outcome {
            self.remember_escaped_error(error);
            self.report_uncaught_error(dom, error);
            self.remember_escaped_error(error);
        }
        self.script_filename = previous_filename;
        self.sync_nested_contexts(dom);
        if self.numeric_vm_stats_enabled {
            eprintln!("render-js bytecode: {:?}", self.numeric_vm_stats);
        }
        outcome
    }

    /// Interpret one compiled script body. Errors escaping this body are
    /// uncaught failures of the whole script; the caller reports them as
    /// window `error` events after they have been source-positioned.
    fn run_compiled_script(
        &mut self,
        dom: &mut Dom,
        statements: &[Statement],
        strict: bool,
        from_revision: DomRevision,
    ) -> Result<ScriptOutcome, JsError> {
        let previous_root_strict = std::mem::replace(&mut self.root_strict, strict);
        self.active_script_kinds.push(false);
        let outcome = self.run_script_statements(dom, statements, from_revision);
        self.active_script_kinds.pop();
        self.root_strict = previous_root_strict;
        outcome
    }

    fn run_script_statements(
        &mut self,
        dom: &mut Dom,
        statements: &[Statement],
        from_revision: DomRevision,
    ) -> Result<ScriptOutcome, JsError> {
        self.instantiate_statements(statements)
            .map_err(|error| self.position_error(error))?;
        let completion = self
            .evaluate_statements(dom, statements)
            .map_err(|error| self.position_error(error))?;
        self.queue_mutation_deliveries(dom);
        let value = match completion {
            Completion::Normal(value) => value,
            Completion::Return(_) | Completion::Break(..) | Completion::Continue(..) => {
                return Err(JsError::new(
                    JsErrorKind::Syntax,
                    "abrupt completion escaped the script body",
                    None,
                ));
            }
        };
        Ok(ScriptOutcome {
            value,
            from_revision,
            to_revision: dom.revision(),
        })
    }

    /// Upper bound on one typed array's element count. Real bundles use small
    /// pools; the bound keeps a hostile `new Float64Array(2**53-1)` from
    /// attempting a multi-gigabyte allocation.
    const MAX_TYPED_ARRAY_ELEMENTS: usize = 1 << 24;

    // Window.parent, Window.self and legacy Window.event use WebIDL [Replaceable].
    // Replacing the public attribute never changes the underlying context.
    fn window_replaceable_attribute(
        &mut self,
        receiver: ObjectId,
        function: NativeFunction,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        use NativeFunction::{
            WindowEventGetter, WindowEventSetter, WindowParentGetter, WindowParentSetter,
            WindowSelfGetter, WindowSelfSetter,
        };
        let realm = self
            .realm_of_global(receiver)
            .filter(|realm| self.realm.window_location_of(*realm).is_some())
            .ok_or_else(|| JsError::type_error("incompatible Window receiver"))?;
        match function {
            WindowParentGetter => Ok(JsValue::Object(self.realm.window_parent_of(realm))),
            WindowSelfGetter => Ok(JsValue::Object(receiver)),
            WindowEventGetter => Ok(self
                .realm
                .current_window_event(realm)
                .map_or(JsValue::Undefined, JsValue::Object)),
            WindowParentSetter | WindowSelfSetter | WindowEventSetter => {
                let name = match function {
                    WindowParentSetter => "parent",
                    WindowEventSetter => "event",
                    _ => "self",
                };
                let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                if !self.realm.define_property(
                    receiver,
                    name,
                    crate::value::PropertyDescriptor {
                        value,
                        writable: true,
                        enumerable: true,
                        configurable: true,
                        getter: None,
                        setter: None,
                    },
                ) {
                    return Err(JsError::type_error("cannot replace Window attribute"));
                }
                Ok(JsValue::Undefined)
            }
            _ => unreachable!("only replaceable Window attributes are dispatched here"),
        }
    }

    /// HTML Window/Document Location getters. A detached document's
    /// browsing context is absent, so its attribute is null.
    fn location_attribute(
        &self,
        receiver: ObjectId,
        function: NativeFunction,
    ) -> Result<JsValue, JsError> {
        use NativeFunction::{DocumentLocationGetter, DocumentLocationSetter};
        let realm = if matches!(function, DocumentLocationGetter | DocumentLocationSetter) {
            let Some(ObjectHost::Document(document)) = self.realm.host_ref(receiver) else {
                return Err(JsError::type_error(
                    "incompatible Document.location receiver",
                ));
            };
            self.realm_of_document(*document)
        } else {
            let Some(realm) = self.realm_of_global(receiver) else {
                return Err(JsError::type_error("incompatible Window.location receiver"));
            };
            if self.realm.window_location_of(realm).is_none() {
                return Err(JsError::type_error("incompatible Window.location receiver"));
            }
            Some(realm)
        };
        Ok(realm
            .and_then(|id| self.realm.window_location_of(id))
            .map_or(JsValue::Null, JsValue::Object))
    }

    /// `WebIDL` `PutForwards`: Get the readonly Location value, then set href
    /// through its genuine setter. This never replaces a window binding.
    fn forward_location_assignment(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        function: NativeFunction,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let JsValue::Object(location) = self.location_attribute(receiver, function)? else {
            return Err(JsError::type_error("Document.location is null"));
        };
        self.set_value(
            dom,
            location,
            "href",
            arguments.first().cloned().unwrap_or(JsValue::Undefined),
        )?;
        Ok(JsValue::Undefined)
    }

    /// Location.href `WebIDL` `USVString` setter. Object conversion runs script
    /// exactly once, before resolving against the current document base.
    fn set_location_href(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        value: &JsValue,
    ) -> Result<JsValue, JsError> {
        use builtins::dom_exception::DomExceptionName;
        if !matches!(self.realm.host_ref(receiver), Some(ObjectHost::Location(_))) {
            return Err(JsError::type_error("incompatible Location href receiver"));
        }
        // The existing embedding request has no nested browsing-context
        // target or cross-origin navigation policy. Refuse those writes
        // rather than accidentally navigating a different document.
        if self.current_realm() != RealmId(0)
            || self.realm.window_location_of(RealmId(0)) != Some(receiver)
        {
            return Err(self.dom_exception(
                DomExceptionName::Security,
                "nested Location navigation is not supported",
            ));
        }
        let text = self.to_string_value(dom, value)?.to_lossy();
        let Some(ObjectHost::Location(base)) = self.realm.host(receiver) else {
            return Err(JsError::type_error("incompatible Location href receiver"));
        };
        let resolved = self
            .reflection_base(dom)
            .unwrap_or_else(|| base.as_ref().clone())
            .join(&text)
            .map_err(|error| {
                self.dom_exception(
                    DomExceptionName::Syntax,
                    format!("invalid navigation URL {text:?}: {error}"),
                )
            })?;
        // A cross-document navigation is queued but the committed URL is
        // unchanged until the embedding loads it. A same-document fragment
        // navigation is visible immediately, as with the History API.
        let mut before = base.as_ref().clone();
        let mut after = resolved.clone();
        before.set_fragment(None);
        after.set_fragment(None);
        if before == after && resolved.fragment().is_some() {
            self.realm.set_location_url(resolved.clone());
            self.reflection_base_cache = None;
        }
        self.pending_navigations.push(NavigationRequest {
            url: resolved.to_string(),
            replace: false,
        });
        Ok(JsValue::Undefined)
    }

    /// Resolve a `location.assign`/`replace` argument against the committed
    /// document URL and queue the navigation for the embedding.
    fn request_location_navigation(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
        function: NativeFunction,
    ) -> Result<JsValue, JsError> {
        let replace = function == NativeFunction::LocationReplace;
        let base = match self.realm.host(receiver) {
            Some(ObjectHost::Location(url)) => url.as_ref().clone(),
            _ => return Err(JsError::type_error("incompatible Location method receiver")),
        };
        let target = required_argument(arguments, 0, if replace { "replace" } else { "assign" })?
            .to_js_string();
        let resolved = base
            .join(&(target).to_lossy())
            .map_err(|error| JsError::dom(format!("invalid navigation URL {target:?}: {error}")))?;
        self.pending_navigations.push(NavigationRequest {
            url: resolved.to_string(),
            replace,
        });
        Ok(JsValue::Undefined)
    }

    /// `location.reload()`: reloads the committed document URL through the
    /// embedding. A reload keeps the current history entry, so it queues an
    /// ordinary navigation like `location.href` assignment.
    fn request_location_reload(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        let url = match self.realm.host(receiver) {
            Some(ObjectHost::Location(url)) => url.to_string(),
            _ => return Err(JsError::type_error("incompatible Location method receiver")),
        };
        self.pending_navigations.push(NavigationRequest {
            url,
            replace: false,
        });
        Ok(JsValue::Undefined)
    }

    /// Writes a `Location` URL component (`protocol`, `host`, `hostname`,
    /// `port`, `pathname`, `search`, or `hash`) per the URL Standard's setter
    /// algorithms. Invalid component values are ignored by the specification,
    /// so only URL parsing failures for `href` propagate as an exception.
    fn assign_location_component(
        &mut self,
        base: &Url,
        property: &str,
        value: &JsValue,
    ) -> Result<(), JsError> {
        let text = value.to_js_string().to_lossy();
        let mut url = base.clone();
        match property {
            "href" => {
                url = base.join(&text).map_err(|error| {
                    JsError::dom(format!("invalid navigation URL {text:?}: {error}"))
                })?;
            }
            "protocol" => {
                let scheme = text.trim_end_matches(':');
                if !scheme.is_empty() {
                    let _ = url.set_scheme(scheme);
                }
            }
            "host" => {
                if let Ok(parsed) = Url::parse(&format!("{}://{text}/", base.scheme())) {
                    if let Some(host) = parsed.host_str() {
                        let _ = url.set_host(Some(host));
                    }
                    let _ = url.set_port(parsed.port());
                }
            }
            "hostname" => {
                if let Ok(parsed) = Url::parse(&format!("{}://{text}/", base.scheme()))
                    && let Some(host) = parsed.host_str()
                {
                    let _ = url.set_host(Some(host));
                }
            }
            "port" => {
                if text.is_empty() {
                    let _ = url.set_port(None);
                } else if let Ok(port) = text.parse::<u16>() {
                    let _ = url.set_port(Some(port));
                }
            }
            "pathname" => {
                url.set_path(&text);
            }
            "search" => {
                if text.is_empty() || text == "?" {
                    url.set_query(None);
                } else {
                    url.set_query(Some(text.strip_prefix('?').unwrap_or(&text)));
                }
            }
            "hash" => {
                if text.is_empty() || text == "#" {
                    url.set_fragment(None);
                } else {
                    url.set_fragment(Some(text.strip_prefix('#').unwrap_or(&text)));
                }
            }
            _ => {
                return Err(JsError::type_error(format!(
                    "Location property {property:?} is read-only"
                )));
            }
        }
        self.realm.set_location_url(url.clone());
        self.pending_navigations.push(NavigationRequest {
            url: url.to_string(),
            replace: false,
        });
        Ok(())
    }

    /// Record a script-requested scroll position: clamp to the document
    /// origin, update the runtime's viewport snapshot so script reads in the
    /// same turn see the requested coordinates, and queue the absolute
    /// position for the embedding, which owns clamping to the scroll range.
    fn record_scroll_position(&mut self, x: f64, y: f64) {
        let current_x = f64::from(self.viewport.x);
        let current_y = f64::from(self.viewport.y);
        let x = if x.is_finite() { x.max(0.0) } else { current_x };
        let y = if y.is_finite() { y.max(0.0) } else { current_y };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "viewport coordinates are small CSS pixel offsets"
        )]
        self.install_viewport(
            self.viewport.width,
            self.viewport.height,
            x as f32,
            y as f32,
        );
        self.pending_scroll_requests.push(ScrollRequest { x, y });
    }

    /// Surface the call-depth limit as a throw-ready `RangeError` instance so
    /// script-level `try`/`catch` and `instanceof RangeError` checks behave
    /// like a real engine. Falls back to the resource-limit error when the
    /// heap cannot admit the error object. The diagnostic trail names the
    /// innermost active frames.
    /// The configured call-depth limit, raised as the platform's `RangeError`.
    fn check_call_depth(&mut self) -> Result<(), JsError> {
        if self.calls_active >= self.limits.max_call_depth {
            return Err(self.call_depth_exceeded());
        }
        Ok(())
    }

    fn call_depth_exceeded(&mut self) -> JsError {
        let trail = self.call_frame_trail(8);
        let message = format!("Maximum call stack size exceeded (near {trail})");
        match self.construct_standard_error(ErrorKind::RangeError, &message) {
            Ok(instance) => JsError::thrown_with_message(instance, message),
            Err(_) => JsError::resource(message),
        }
    }

    /// Surface a throw-ready `RangeError` instance with the given message.
    pub(in crate::runtime) fn range_error(&mut self, message: &str) -> JsError {
        self.native_error("RangeError", ErrorKind::RangeError, message)
    }

    /// A `URIError` thrown from the engine (ECMA-262 19.2.6).
    pub(super) fn uri_error(&mut self, message: &str) -> JsError {
        self.native_error("URIError", ErrorKind::UriError, message)
    }

    /// A native error instance of the global constructor `name`, thrown as a
    /// script exception. Without that constructor a `TypeError` stands in.
    fn native_error(&mut self, name: &str, _kind: ErrorKind, message: &str) -> JsError {
        match self.realm.global(name) {
            Some(JsValue::Object(constructor)) => {
                match self.error_instance_for(constructor, Some(message)) {
                    Ok(instance) => JsError::thrown(JsValue::Object(instance)),
                    Err(_) => JsError::type_error(message),
                }
            }
            _ => JsError::type_error(message),
        }
    }

    /// Temporary: statement tracing gate for offline diagnostics.
    fn statement_trace_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var("RENDER_JS_TRACE").is_ok())
    }

    fn depth_trace_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var("RENDER_JS_DEPTH").is_ok())
    }

    fn binding_trace_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var("RENDER_JS_BINDINGS").is_ok())
    }

    fn step_trace_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var("RENDER_JS_STEP_TRACE").is_ok())
    }

    /// `RENDER_JS_FRAME_OFFSETS` diagnostic: frame labels and error messages
    /// carry the source offset and script name. Checked when a label is
    /// materialized, never on the ordinary call path.
    fn frame_offsets_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("RENDER_JS_FRAME_OFFSETS").is_some())
    }

    /// `RENDER_TRACE_NATIVE` diagnostic: log every native dispatch. Cached so
    /// the environment is not consulted once per builtin call.
    fn native_trace_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("RENDER_TRACE_NATIVE").is_some())
    }

    /// `RENDER_TRACE_NATIVE_SLOW` diagnostic: log native dispatches over 50 ms.
    fn native_slow_trace_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("RENDER_TRACE_NATIVE_SLOW").is_some())
    }

    fn consume_step(&mut self) -> Result<(), JsError> {
        if self.steps_remaining.is_multiple_of(1_000_000) && Self::step_trace_enabled() {
            eprintln!(
                "render-js steps={} offset={} stack={:?}",
                self.limits.max_execution_steps - self.steps_remaining,
                self.last_statement_offset,
                self.debug_call_stack()
            );
        }
        if self.steps_remaining.is_multiple_of(1024)
            && self
                .agent_stop
                .as_ref()
                .is_some_and(|stop| stop.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Err(JsError::resource("embedding terminated the JS agent"));
        }
        if self.steps_remaining == 0 {
            return Err(
                JsError::resource("JavaScript execution step limit exceeded")
                    .at_offset(self.last_statement_offset),
            );
        }
        self.steps_remaining = self.steps_remaining.saturating_sub(1);
        Ok(())
    }

    /// Keeps the current scope chain alive as a collector root before the
    /// runtime swaps it for another one. Returns the depth to hand to
    /// `resume_scopes` once the chain is back in place.
    fn suspend_scopes(&mut self) -> usize {
        let depth = self.suspended_environments.len();
        self.suspended_environments.push(self.environment.clone());
        depth
    }

    /// Releases the roots that `suspend_scopes` returned `depth` for.
    fn resume_scopes(&mut self, depth: usize) {
        self.suspended_environments.truncate(depth);
    }

    fn call_native_dispatch(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        self.dispatch_worker_native(dom, function, receiver, arguments)
    }
}

/// Map a runtime error kind onto the global error constructor used to
/// synthesize the `error` field of window `error` events when no script value
/// was thrown.
fn standard_error_kind(kind: JsErrorKind) -> ErrorKind {
    match kind {
        JsErrorKind::Syntax => ErrorKind::SyntaxError,
        JsErrorKind::Reference => ErrorKind::ReferenceError,
        JsErrorKind::Type => ErrorKind::TypeError,
        JsErrorKind::Dom | JsErrorKind::Throw | JsErrorKind::ResourceLimit => ErrorKind::Error,
    }
}

/// Byte offsets where each line of `source` starts (line 1 starts at 0).
fn build_line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0_usize];
    for (index, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(index + 1);
        }
    }
    starts
}

/// Translate a byte offset into a 1-based (line, column) pair.
fn resolve_position(line_starts: &[usize], offset: usize) -> Option<(usize, usize)> {
    let mut line = line_starts
        .binary_search(&offset)
        .unwrap_or_else(|insertion| insertion.saturating_sub(1));
    if line >= line_starts.len() {
        line = line_starts.len().saturating_sub(1);
    }
    let line_start = line_starts.get(line)?;
    if offset < *line_start {
        return None;
    }
    Some((line + 1, offset - line_start + 1))
}
