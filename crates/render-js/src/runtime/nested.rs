//! Nested browsing contexts: an `<iframe>` displays its own document, in its
//! own realm, with its own classic scripts, and the windows of a page can post
//! messages to each other (HTML 4.8.5, 9.4.3).
//!
//! One heap holds every realm of a page, and one DOM arena holds every
//! document, so a node id names one node for the whole page. A frame's document
//! is parsed into the arena, bound to a new realm, and its scripts run in that
//! realm. Frame work is scheduled as internal tasks on the timer requests that
//! the embedding already drains, so no new entry point is needed.
//!
//! When an iframe is connected it gets an `about:blank` realm at once, so
//! `contentWindow` is usable straight after insertion. Its document is loaded
//! in a later task, and its `load` event is a task after that.
//!
//! Painting is separate from this module: the embedding renderer asks for the
//! document each frame displays (see `JsRuntime::frame_documents`) and renders
//! that root into the iframe's content box.
//!
//! Not implemented: `window.open`, the cross-origin restrictions on frames
//! (network frames are limited to the same origin until isolation is ready),
//! full `WindowProxy` identity on navigation, and the `onmessage` attribute handler.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Debug;

use render_dom::{Dom, Namespace, NodeId, NodeKind};
use url::Url;

use super::builtins::dom_exception::DomExceptionName;
use super::{INTRINSICS_PRELUDE_SOURCE, JsRuntime, PRELUDE_SOURCE};
use crate::{
    DocumentReadyState, FetchCredentials, FetchOutcome, JsError, JsValue, NavigationRequest,
    ObjectId, PendingFetch, RealmId, TimerRequest,
};

/// The host's source of the documents and scripts that nested browsing
/// contexts load by URL.
pub trait DocumentLoader: Debug {
    /// The text of the resource at `url`, or `None` when it cannot be loaded.
    fn load_text(&mut self, url: &Url) -> Option<String>;
}

/// A browsing context the runtime hosts: the realm and the document it displays.
#[derive(Clone, Debug)]
pub(super) struct BrowsingContextRecord {
    /// The displayed document. `None` for a realm made by `CreateRealm`, which
    /// displays no document.
    pub(super) document: Option<NodeId>,
    /// The base URL that relative URLs in the document resolve against. It is
    /// the document's own URL, except for an `about:blank` or `about:srcdoc`
    /// document, which takes the base URL of the document that created its
    /// iframe (HTML 7.4.2.3). `location` reports the document's own URL, which
    /// the realm's host globals hold.
    pub(super) base: Url,
    /// The serialised origin of the document. An `about:blank` or `about:srcdoc`
    /// document takes its creator's origin, so it is not opaque (HTML 7.4.2.3).
    pub(super) origin: String,
    /// The iframe element that embeds the context, `None` for the page.
    pub(super) frame: Option<NodeId>,
    /// Non-document realms created by a child (e.g. `ShadowRealm` or worker)
    /// cannot escape the child document's module fetch restrictions.
    pub(super) module_scope_owner: Option<RealmId>,
    /// The parser lifecycle of this document; never use the parent's state.
    pub(super) ready_state: DocumentReadyState,
}

impl BrowsingContextRecord {
    /// A context whose base URL and origin are its own URL's.
    pub(super) fn own(document: Option<NodeId>, url: Url, frame: Option<NodeId>) -> Self {
        let origin = url.origin().ascii_serialization();
        Self {
            document,
            base: url,
            origin,
            frame,
            module_scope_owner: None,
            ready_state: DocumentReadyState::Loading,
        }
    }
}

/// Work the runtime scheduled for itself. See the module comment.
#[derive(Clone, Debug)]
pub(super) enum InternalTask {
    /// Host-enqueued cleanup after a real GC declared a target dead.
    FinalizationCleanup { registry: ObjectId },
    /// Load the document of an iframe that was given an `about:blank` realm.
    LoadFrame { frame: NodeId, generation: u64 },
    /// Fire `load` at an iframe once its document has loaded.
    FrameLoad { frame: NodeId, generation: u64 },
    /// Execute the next ready classic script in parser order.
    FrameScripts { frame: NodeId, generation: u64 },
    /// Complete the parser-scheduled module script after the evaluation job
    /// has had its microtask checkpoint. A pending top-level await does not
    /// delay the element's load or the document's `DOMContentLoaded`.
    FrameModuleFinished {
        script: FrameModuleScript,
        result: FrameModuleResult,
    },
    /// A frame was detached while a page load event was delayed.
    FinishPageLoad,
    /// Deliver a `message` event to the window of `target`. The data is already
    /// a structured clone of what the sender posted.
    PostMessage {
        target: RealmId,
        source: RealmId,
        data: JsValue,
        origin: String,
    },
    /// Load the classic script of a worker created by `new Worker`.
    WorkerLoad { worker: u64 },
    /// Deliver a page-to-worker message in the worker's realm.
    WorkerMessage { worker: u64, data: JsValue },
    /// Deliver a worker-to-page message at the page's `Worker` object.
    WorkerPageMessage { worker: u64, data: JsValue },
}

/// Where a connected iframe stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameState {
    /// Its document load is scheduled and it has no realm yet.
    Pending,
    /// The realm it displays.
    Realm(RealmId),
    /// No realm could be made for it, so it has no window and never loads.
    Refused,
}

/// A browser transfer correlated to a particular connected frame and document.
#[derive(Debug)]
pub(super) enum NestedFetch {
    Document {
        frame: NodeId,
        generation: u64,
        url: Url,
    },
    Script {
        frame: NodeId,
        generation: u64,
        realm: RealmId,
    },
}

#[derive(Debug)]
enum FrameScriptState {
    Waiting(u64),
    Inline,
    Ready(String),
    Module,
    Failed,
}

#[derive(Debug)]
struct FrameScript {
    node: NodeId,
    url: Option<Url>,
    external: bool,
    state: FrameScriptState,
}

#[derive(Debug)]
pub(super) struct FrameScriptQueue {
    generation: u64,
    realm: RealmId,
    scripts: VecDeque<FrameScript>,
    waiting_module: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrameModuleScript {
    pub(super) frame: NodeId,
    pub(super) generation: u64,
    pub(super) realm: RealmId,
    pub(super) node: NodeId,
    pub(super) external: bool,
}

#[derive(Clone, Debug)]
pub(super) enum FrameModuleResult {
    Evaluated,
    Failed(JsError),
}

/// Source identity of a connected frame. A navigation invalidates every old
/// fetch and task, including a change away and back to the same URL.
#[derive(Debug)]
pub(super) struct FrameSource {
    generation: u64,
    src: Option<String>,
    srcdoc: Option<String>,
    restricted: bool,
}

impl FrameSource {
    fn matches(&self, dom: &Dom, frame: NodeId) -> bool {
        self.src.as_deref() == dom.attribute(frame, "src").ok().flatten()
            && self.srcdoc.as_deref() == dom.attribute(frame, "srcdoc").ok().flatten()
            && self.restricted == frame_restricted(dom, frame)
    }
}

// Limit outstanding work independently of author fetch(), and the source bytes
// retained while waiting for earlier scripts. The embedding also caps bodies.
const MAX_NESTED_FETCHES: usize = 128;
const MAX_NESTED_RETAINED_SOURCE_BYTES: usize = 16 * 1024 * 1024;

/// Bounded native execution evidence, available only when an embedder opts in.
/// Unlike console output, page script cannot manufacture these records.
#[derive(Clone, Debug, Default)]
pub struct NestedScriptAudit {
    pub records: Vec<NestedScriptAuditRecord>,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct NestedScriptAuditRecord {
    pub document: Url,
    pub script: Url,
    pub status: &'static str,
    /// The actual compile or runtime failure phase, if any.
    pub failure_phase: Option<&'static str>,
    /// Compiler-reported intrinsic exception type, not a page-owned string.
    pub error_type: Option<&'static str>,
}

const MAX_AUDIT_SCRIPT_RECORDS: usize = 4096;
const MAX_AUDIT_SCRIPT_URL_BYTES: usize = 4096;

const ABOUT_BLANK: &str = "about:blank";
const ABOUT_SRCDOC: &str = "about:srcdoc";

/// Objects one browsing context's built-ins take, measured at 1,843 on the
/// current intrinsics. Checked before a realm is built, with some headroom.
const REALM_HEAP_OBJECTS: usize = 2_048;

impl JsRuntime {
    /// Installs the host's loader for the documents and scripts of nested
    /// browsing contexts. Without one, a frame's `src` cannot load.
    pub fn set_document_loader(&mut self, loader: Box<dyn DocumentLoader>) {
        self.document_loader = Some(loader);
    }

    /// The browser enables same-origin child navigation only after checking the
    /// top-level response policy. Unknown embedding policy remains disabled.
    pub fn set_nested_network_allowed(&mut self, allowed: bool) {
        self.nested_network_allowed = allowed;
    }

    /// Record external child script completion for the host. This is opt-in,
    /// not a web-exposed callback or a substitute for the page's own harness.
    pub fn set_nested_script_audit(&mut self, enabled: bool) {
        self.nested_script_audit = enabled.then(NestedScriptAudit::default);
    }

    /// Consume the bounded diagnostic record; normal pages have no buffer.
    pub fn take_nested_script_audit(&mut self) -> Option<NestedScriptAudit> {
        self.nested_script_audit.take()
    }

    fn root_meta_csp(&mut self, dom: &Dom) -> bool {
        let revision = dom.revision();
        if let Some((previous, has_csp)) = self.nested_meta_csp
            && (has_csp || previous == revision)
        {
            // Once encountered, removing a meta CSP is not permission to
            // loosen it in this document. Keep the conservative decision.
            return has_csp;
        }
        let has_csp = has_frame_meta_csp(dom);
        self.nested_meta_csp = Some((revision, has_csp));
        has_csp
    }

    fn nested_network_permitted(&mut self, dom: &Dom) -> bool {
        self.nested_network_allowed && !self.root_meta_csp(dom)
    }

    pub(super) fn script_content_handler_permitted(&mut self, dom: &Dom) -> bool {
        let http = self
            .contexts
            .first()
            .is_some_and(|context| matches!(context.base.scheme(), "http" | "https"));
        (!http || self.nested_network_allowed) && !self.root_meta_csp(dom)
    }

    /// The network scope of a dynamic import initiated by a child document.
    /// Until cross-origin `WindowProxy` and child import maps are implemented,
    /// the browser may only load an exact same-origin module graph without
    /// redirects, in a still-connected context whose policy permits it.
    pub(super) fn nested_module_scope(
        &mut self,
        dom: &mut Dom,
    ) -> Result<Option<(RealmId, String)>, JsError> {
        let Some(realm) = self.nested_module_owner(self.current_realm()) else {
            return Ok(None);
        };
        if !self.nested_module_owner_allowed(dom, realm) {
            return Err(JsError::type_error(
                "nested module import blocked by document policy",
            ));
        }
        Ok(Some((realm, self.contexts[realm.0].origin.clone())))
    }

    pub(super) fn nested_module_owner(&self, realm: RealmId) -> Option<RealmId> {
        let context = &self.contexts[realm.0];
        context.frame.map(|_| realm).or(context.module_scope_owner)
    }

    /// Recheck a graph's initiating child on each browser fetch round and
    /// settlement. A stale or policy-denied document cannot schedule more
    /// module requests or evaluate the old graph in a new realm.
    pub(super) fn nested_module_owner_allowed(&mut self, dom: &mut Dom, realm: RealmId) -> bool {
        self.sync_nested_contexts(dom);
        self.contexts[realm.0].frame.is_some_and(|frame| {
            self.frames.get(&frame) == Some(&FrameState::Realm(realm))
                && !frame_restricted(dom, frame)
                && same_origin_http(&self.contexts[realm.0].base, &self.contexts[realm.0].origin)
        }) && self.nested_network_permitted(dom)
    }

    /// Discover parser-connected frames and report whether any current child
    /// document still delays the top-level window load event.
    #[must_use]
    pub fn prepare_connected_frames(&mut self, dom: &mut Dom) -> bool {
        self.sync_nested_contexts(dom);
        !self.frames_loading.is_empty()
    }

    /// The realm of the browsing context that displays `document`, if any.
    pub(super) fn realm_of_document(&self, document: NodeId) -> Option<RealmId> {
        self.contexts
            .iter()
            .position(|context| context.document == Some(document))
            .map(RealmId)
    }

    /// The realm that owns `node`: the context whose document is the root of
    /// the tree `node` is in. A node in no context's tree, such as one that was
    /// created and not yet inserted, belongs to the running realm.
    pub(super) fn realm_of_node(&self, dom: &Dom, node: NodeId) -> RealmId {
        let root = root_of(dom, node);
        if let Some(realm) = self.realm_of_document(root) {
            return realm;
        }
        // Otherwise the node belongs to the realm of its node document, which is
        // a browsing context's document or a document a script made (DOM §4.4).
        let owner = dom.node_document(node).unwrap_or(root);
        if let Some(realm) = self.realm_of_document(owner) {
            return realm;
        }
        self.created_document(owner)
            .map_or_else(|| self.realm.current_realm(), |created| created.realm)
    }

    /// The realm whose global object is `global`, if it is a window.
    pub(super) fn realm_of_global(&self, global: ObjectId) -> Option<RealmId> {
        (0..self.contexts.len())
            .map(RealmId)
            .find(|realm| self.realm.global_of(*realm) == global)
    }

    /// The `contentWindow` (or, with `document`, the `contentDocument`) of the
    /// iframe `frame`, or `null` when the frame has no browsing context.
    pub(super) fn frame_content(
        &mut self,
        dom: &mut Dom,
        frame: NodeId,
        document: bool,
    ) -> JsValue {
        self.sync_nested_contexts(dom);
        if frame_restricted(dom, frame) {
            return JsValue::Null;
        }
        if self.frames.get(&frame) == Some(&FrameState::Pending) {
            // A frame that has not loaded yet shows its about:blank window, which is
            // made now, on first use, so a frame nobody inspects costs one realm.
            self.create_blank_context(dom, frame);
        }
        match self.frames.get(&frame) {
            Some(FrameState::Realm(realm)) => JsValue::Object(if document {
                self.realm.document_of(*realm)
            } else {
                self.realm.global_of(*realm)
            }),
            _ => JsValue::Null,
        }
    }

    /// Brings every connected iframe up to date. A connected frame that is not
    /// yet known is scheduled to load; a frame that is no longer connected loses
    /// its state. Only a tree that changed since the last scan is searched.
    pub(super) fn sync_nested_contexts(&mut self, dom: &mut Dom) {
        if self.nested_scan_revision == Some(dom.revision()) {
            return;
        }
        self.nested_scan_revision = Some(dom.revision());
        // Traverse only currently displayed documents. Old realms may remain
        // reachable via JS references, but their disconnected descendants do
        // not get to start new network work.
        let mut documents: Vec<NodeId> = self
            .contexts
            .first()
            .and_then(|context| context.document)
            .into_iter()
            .collect();
        let mut frames = Vec::new();
        while let Some(document) = documents.pop() {
            let start = frames.len();
            collect_html_elements(dom, document, "iframe", &mut frames);
            for frame in &frames[start..] {
                if let Some(FrameState::Realm(realm)) = self.frames.get(frame)
                    && self
                        .frame_sources
                        .get(frame)
                        .is_some_and(|source| source.matches(dom, *frame))
                    && let Some(child) = self.contexts[realm.0].document
                {
                    documents.push(child);
                }
            }
        }
        let connected: BTreeSet<NodeId> = frames.iter().copied().collect();
        self.frames.retain(|frame, _| connected.contains(frame));
        self.nested_scripts
            .retain(|frame, _| connected.contains(frame));
        self.frame_sources
            .retain(|frame, _| connected.contains(frame));
        let removed_loading_frame = self
            .frames_loading
            .iter()
            .any(|frame| !connected.contains(frame));
        self.frames_loading
            .retain(|frame| connected.contains(frame));
        self.frames_ready_for_window_load
            .retain(|frame, _| connected.contains(frame));
        for frame in frames {
            if self
                .frame_sources
                .get(&frame)
                .is_some_and(|source| source.matches(dom, frame))
            {
                continue;
            }
            let generation = self.next_frame_generation;
            self.next_frame_generation += 1;
            self.frame_sources.insert(
                frame,
                FrameSource {
                    generation,
                    src: dom
                        .attribute(frame, "src")
                        .ok()
                        .flatten()
                        .map(str::to_owned),
                    srcdoc: dom
                        .attribute(frame, "srcdoc")
                        .ok()
                        .flatten()
                        .map(str::to_owned),
                    restricted: frame_restricted(dom, frame),
                },
            );
            self.nested_scripts.remove(&frame);
            self.frames_ready_for_window_load.remove(&frame);
            self.frames_loading.insert(frame);
            self.frames.insert(frame, FrameState::Pending);
            self.schedule(InternalTask::LoadFrame { frame, generation });
        }
        // A disconnected/replaced child cannot reuse old module records.
        // Keep loading groups until the embedding rejects them (their
        // pending promises must still settle); discard completed entries now.
        if !self.child_module_loads.is_empty() {
            let live_realms: BTreeSet<usize> = self
                .frames
                .values()
                .filter_map(|state| match state {
                    FrameState::Realm(realm) => Some(realm.0),
                    _ => None,
                })
                .collect();
            self.child_module_loads.retain(|key, state| {
                live_realms.contains(&key.realm)
                    || matches!(state, super::module::ChildModuleLoad::Loading { .. })
            });
        }
        if removed_loading_frame {
            self.schedule(InternalTask::FinishPageLoad);
        }
    }

    fn current_frame_generation(&self, dom: &Dom, frame: NodeId, generation: u64) -> bool {
        self.frame_sources
            .get(&frame)
            .is_some_and(|source| source.generation == generation && source.matches(dom, frame))
    }

    /// Gives a pending iframe its `about:blank` realm. A frame that cannot get
    /// one, because the heap has no room, is refused and has no window.
    fn create_blank_context(&mut self, dom: &mut Dom, frame: NodeId) {
        let document = dom.graft_document(Dom::new());
        match self.create_browsing_context(dom, document, &blank_url(), Some(frame)) {
            Ok(realm) => {
                // The temporary initial about:blank document already exists
                // while a later network navigation is being prepared.
                self.contexts[realm.0].ready_state = DocumentReadyState::Complete;
                self.link_context(dom, realm);
                self.frames.insert(frame, FrameState::Realm(realm));
            }
            Err(_) => {
                self.frames.insert(frame, FrameState::Refused);
            }
        }
    }

    /// Creates the realm of a browsing context that displays `document`, with
    /// the built-ins that every realm gets, and records the context. Fails
    /// without allocating when the heap cannot hold a realm, so a page that has
    /// used its heap keeps running.
    fn create_browsing_context(
        &mut self,
        dom: &mut Dom,
        document: NodeId,
        url: &Url,
        frame: Option<NodeId>,
    ) -> Result<RealmId, JsError> {
        self.ensure_heap_capacity(REALM_HEAP_OBJECTS)?;
        let context = self.new_context(dom, Some(document), url, frame);
        let realm = self.realm.create_document_realm(document, url);
        self.push_realm_state(context);
        self.with_realm(realm, |runtime| {
            runtime.run_self_hosted(dom, INTRINSICS_PRELUDE_SOURCE)?;
            runtime.run_self_hosted(dom, PRELUDE_SOURCE)
        })?;
        Ok(realm)
    }

    /// The record of a context that displays `url`. An `about:blank` or
    /// `about:srcdoc` document in an iframe takes the base URL and origin of the
    /// iframe's own document, so a window it posts to sees a same-origin sender.
    fn new_context(
        &self,
        dom: &Dom,
        document: Option<NodeId>,
        url: &Url,
        frame: Option<NodeId>,
    ) -> BrowsingContextRecord {
        let creator = frame.map(|frame| self.realm_of_node(dom, frame));
        match creator {
            Some(creator) if inherits_creator_origin(url) => BrowsingContextRecord {
                document,
                base: self.contexts[creator.0].base.clone(),
                origin: self.contexts[creator.0].origin.clone(),
                frame,
                module_scope_owner: None,
                ready_state: DocumentReadyState::Loading,
            },
            _ => BrowsingContextRecord::own(document, url.clone(), frame),
        }
    }

    /// Points the `parent`, `top` and `frameElement` of a context at its
    /// embedding.
    fn link_context(&mut self, dom: &Dom, realm: RealmId) {
        let global = self.realm.global_of(realm);
        let Some(frame) = self.contexts[realm.0].frame else {
            self.realm
                .set_frame_relations(realm, global, global, JsValue::Null);
            return;
        };
        let owner = self.realm_of_node(dom, frame);
        let owner_global = self.realm.global_of(owner);
        let top = self.top_realm_of(dom, owner);
        let top_global = self.realm.global_of(top);
        let frame_element = self
            .with_realm(owner, |runtime| runtime.wrap_node(dom, frame))
            .unwrap_or(JsValue::Null);
        self.realm
            .set_frame_relations(realm, owner_global, top_global, frame_element);
    }

    /// The top-level context above `realm`.
    fn top_realm_of(&self, dom: &Dom, realm: RealmId) -> RealmId {
        let mut current = realm;
        while let Some(frame) = self.contexts[current.0].frame {
            current = self.realm_of_node(dom, frame);
        }
        current
    }

    /// Schedules `task` as an event-loop task. The embedding runs it when it
    /// fires the timer, which is the same path a `setTimeout(0)` takes.
    pub(super) fn schedule(&mut self, task: InternalTask) {
        let id = self.next_timer_id;
        self.next_timer_id += 1;
        self.internal_tasks.insert(id, task);
        self.pending_timer_requests
            .push(TimerRequest::Schedule { id, delay_ms: 0.0 });
    }

    /// Runs one scheduled task. The caller has reset the execution budget.
    pub(super) fn run_internal_task(
        &mut self,
        dom: &mut Dom,
        task: InternalTask,
    ) -> Result<(), JsError> {
        let outcome = match task {
            InternalTask::FinalizationCleanup { registry } => {
                self.run_finalization_cleanup(dom, registry)
            }
            InternalTask::LoadFrame { frame, generation } => {
                self.load_frame(dom, frame, generation)
            }
            InternalTask::FrameLoad { frame, generation } => {
                self.fire_frame_load(dom, frame, generation)
            }
            InternalTask::FrameScripts { frame, generation } => {
                self.advance_frame_scripts(dom, frame, generation)
            }
            InternalTask::FrameModuleFinished { script, result } => {
                self.finish_frame_module(dom, script, &result)
            }
            InternalTask::FinishPageLoad => Ok(()),
            InternalTask::PostMessage {
                target,
                source,
                data,
                origin,
            } => self.deliver_message(dom, target, source, data, origin),
            InternalTask::WorkerLoad { worker } => {
                self.run_worker_load(dom, worker);
                Ok(())
            }
            InternalTask::WorkerMessage { worker, data } => {
                self.deliver_worker_message(dom, worker, &data)
            }
            InternalTask::WorkerPageMessage { worker, data } => {
                self.deliver_worker_page_message(dom, worker, &data)
            }
        };
        self.queue_mutation_deliveries(dom);
        self.sync_nested_contexts(dom);
        let loads = self.advance_waiting_load_events(dom);
        outcome.and(loads)
    }

    /// Loads the document of an iframe: parses it, gives it its own realm, runs
    /// its scripts, and schedules the iframe's `load` event.
    fn load_frame(&mut self, dom: &mut Dom, frame: NodeId, generation: u64) -> Result<(), JsError> {
        if !self.current_frame_generation(dom, frame, generation) {
            return Ok(());
        }
        // A frame removed since it was scheduled, or refused, loads nothing.
        match self.frames.get(&frame) {
            None | Some(FrameState::Refused) => return Ok(()),
            Some(FrameState::Pending | FrameState::Realm(_)) => {}
        }
        if self.realm_of_document(root_of(dom, frame)).is_none() {
            self.frames.remove(&frame);
            return Ok(());
        }
        if frame_restricted(dom, frame) {
            self.frames.insert(frame, FrameState::Refused);
            self.schedule(InternalTask::FrameLoad { frame, generation });
            return Ok(());
        }
        let owner = self.realm_of_node(dom, frame);
        let base = self.contexts[owner.0].base.clone();
        // Unit-test embeddings may supply deterministic synchronous documents.
        // Real browser embeddings instead use the existing asynchronous fetch
        // queue, including independent request settlement and cancellation.
        if self.document_loader.is_none()
            && dom.attribute(frame, "srcdoc").ok().flatten().is_none()
            && let Some(src) = dom.attribute(frame, "src").ok().flatten()
            && !src.trim().is_empty()
        {
            let url = base.join(src.trim()).ok();
            if url.as_ref().is_some_and(|url| url.as_str() == ABOUT_BLANK) {
                return self.install_frame_document(dom, frame, generation, &blank_url(), "");
            }
            if let Some(url) = url
                && self.nested_network_permitted(dom)
                && same_origin_http(&url, &self.contexts[owner.0].origin)
                && self.pending_nested_fetches.len() < MAX_NESTED_FETCHES
            {
                self.queue_nested_fetch(
                    &url,
                    NestedFetch::Document {
                        frame,
                        generation,
                        url: url.clone(),
                    },
                );
                return Ok(());
            }
            // We do not yet implement cross-origin `WindowProxy` isolation. Do
            // not expose a foreign document, even if its server permits CORS.
            self.frames.insert(frame, FrameState::Refused);
            self.schedule(InternalTask::FrameLoad { frame, generation });
            return Ok(());
        }
        let (url, source) = self.frame_document_source(dom, frame, &base);
        self.install_frame_document(dom, frame, generation, &url, &source)
    }

    fn install_frame_document(
        &mut self,
        dom: &mut Dom,
        frame: NodeId,
        generation: u64,
        url: &Url,
        source: &str,
    ) -> Result<(), JsError> {
        if url.as_str() == ABOUT_BLANK
            && let Some(FrameState::Realm(_)) = self.frames.get(&frame)
        {
            self.schedule(InternalTask::FrameLoad { frame, generation });
            return Ok(());
        }
        let child = render_html::parse_document(source).dom;
        // Until complete CSP processing is connected to child contexts, fail
        // closed for documents which ask for a policy we cannot enforce.
        if self.document_loader.is_none() && has_frame_meta_csp(&child) {
            self.frames.insert(frame, FrameState::Refused);
            self.schedule(InternalTask::FrameLoad { frame, generation });
            return Ok(());
        }
        let document = dom.graft_document(child);
        let Ok(realm) = self.create_browsing_context(dom, document, url, Some(frame)) else {
            if self.frames.get(&frame) == Some(&FrameState::Pending) {
                self.frames.insert(frame, FrameState::Refused);
            }
            self.schedule(InternalTask::FrameLoad { frame, generation });
            return Ok(());
        };
        self.link_context(dom, realm);
        self.frames.insert(frame, FrameState::Realm(realm));
        self.nested_scan_revision = None;
        let document_base = self.contexts[realm.0].base.clone();
        if self.document_loader.is_none() {
            self.queue_frame_scripts(dom, frame, generation, realm, document, &document_base);
            return Ok(());
        }
        self.with_realm(realm, |runtime| {
            runtime.run_document_scripts(dom, document, &document_base);
        });
        self.finish_frame_scripts(dom, frame, generation, realm)
    }

    fn finish_frame_scripts(
        &mut self,
        dom: &mut Dom,
        frame: NodeId,
        generation: u64,
        realm: RealmId,
    ) -> Result<(), JsError> {
        self.sync_nested_contexts(dom);
        if !self.current_frame_generation(dom, frame, generation)
            || self.frames.get(&frame) != Some(&FrameState::Realm(realm))
        {
            return Ok(());
        }
        let mut result = Ok(());
        if self.contexts[realm.0].ready_state == DocumentReadyState::Loading {
            result = self.dispatch_child_ready_state(dom, realm, DocumentReadyState::Interactive);
            self.sync_nested_contexts(dom);
            if !self.current_frame_generation(dom, frame, generation)
                || self.frames.get(&frame) != Some(&FrameState::Realm(realm))
            {
                return result;
            }
            if let Some(document) = self.contexts[realm.0].document {
                let dispatched = self.with_realm(realm, |runtime| {
                    let event = runtime.create_event_object(
                        "DOMContentLoaded",
                        true,
                        false,
                        false,
                        true,
                    )?;
                    runtime.dispatch_prepared_event(dom, document, event, "DOMContentLoaded", true)
                });
                result = result.and(dispatched.map(|_| ()));
            }
            self.sync_nested_contexts(dom);
        }
        if self.current_frame_generation(dom, frame, generation)
            && self.frames.get(&frame) == Some(&FrameState::Realm(realm))
        {
            self.frames_ready_for_window_load
                .insert(frame, (generation, realm));
        }
        result.and(self.advance_waiting_load_events(dom))
    }

    fn dispatch_child_ready_state(
        &mut self,
        dom: &mut Dom,
        realm: RealmId,
        state: DocumentReadyState,
    ) -> Result<(), JsError> {
        let Some(document) = self.contexts[realm.0].document else {
            return Ok(());
        };
        if self.contexts[realm.0].ready_state == state {
            return Ok(());
        }
        self.contexts[realm.0].ready_state = state;
        self.with_realm(realm, |runtime| {
            let event =
                runtime.create_event_object("readystatechange", false, false, false, true)?;
            runtime.dispatch_prepared_event(dom, document, event, "readystatechange", false)
        })?;
        Ok(())
    }

    /// Delay each window's load event until its connected descendant frames
    /// have loaded. The root page load likewise waits for already connected
    /// frames; script turns and fetch settlements remain asynchronous.
    fn advance_waiting_load_events(&mut self, dom: &mut Dom) -> Result<(), JsError> {
        let ready: Vec<_> = self
            .frames_ready_for_window_load
            .iter()
            .filter_map(|(frame, (generation, realm))| {
                (!self
                    .frames_loading
                    .iter()
                    .any(|child| self.realm_of_node(dom, *child) == *realm))
                .then_some((*frame, *generation, *realm))
            })
            .collect();
        let mut load_result = Ok(());
        for (frame, generation, realm) in ready {
            self.frames_ready_for_window_load.remove(&frame);
            if self.current_frame_generation(dom, frame, generation)
                && self.frames.get(&frame) == Some(&FrameState::Realm(realm))
            {
                let result =
                    self.dispatch_child_ready_state(dom, realm, DocumentReadyState::Complete);
                self.sync_nested_contexts(dom);
                let result = if self.current_frame_generation(dom, frame, generation)
                    && self.frames.get(&frame) == Some(&FrameState::Realm(realm))
                {
                    let result = result.and(self.dispatch_window_load(dom, realm));
                    self.schedule(InternalTask::FrameLoad { frame, generation });
                    result
                } else {
                    result
                };
                load_result = load_result.and(result);
            }
        }
        if self.pending_page_load && self.frames_loading.is_empty() {
            self.pending_page_load = false;
            let result = self.dispatch_window_load(dom, RealmId::default());
            load_result = load_result.and(result);
        }
        load_result
    }

    /// The embedding must reject redirected or cross-origin responses for
    /// these transfers, even if a remote server supplies CORS headers.
    #[must_use]
    pub fn is_pending_nested_fetch(&self, id: u64) -> bool {
        self.pending_nested_fetches.contains_key(&id)
    }

    fn queue_nested_fetch(&mut self, url: &Url, resource: NestedFetch) -> u64 {
        let id = self.next_fetch_id;
        self.next_fetch_id += 1;
        let mut request_url = url.clone();
        request_url.set_fragment(None);
        let accept = match &resource {
            NestedFetch::Document { .. } => "text/html",
            NestedFetch::Script { .. } => "*/*",
        };
        self.pending_nested_fetches.insert(id, resource);
        self.pending_fetch_requests.push(PendingFetch {
            id,
            url: request_url.to_string(),
            method: "GET".to_owned(),
            headers: vec![("Accept".to_owned(), accept.to_owned())],
            body: None,
            credentials: FetchCredentials::SameOrigin,
        });
        id
    }

    /// Connect ordinary classic scripts without blocking the main thread.
    /// Fetch classic external scripts concurrently and execute them in document
    /// order. Ordinary parser-inserted modules defer until these scripts are
    /// done; async modules and classic async/defer scheduling remain separate.
    fn queue_frame_scripts(
        &mut self,
        dom: &Dom,
        frame: NodeId,
        generation: u64,
        realm: RealmId,
        document: NodeId,
        base: &Url,
    ) {
        let mut nodes = Vec::new();
        collect_html_elements(dom, document, "script", &mut nodes);
        let origin = self.contexts[realm.0].origin.clone();
        let network_permitted = self.nested_network_permitted(dom);
        let mut scripts = VecDeque::new();
        let mut modules = VecDeque::new();
        for node in nodes {
            if is_parser_deferred_module(dom, node) {
                let src = dom.attribute(node, "src").ok().flatten();
                modules.push_back(FrameScript {
                    node,
                    url: src
                        .filter(|src| !src.trim().is_empty())
                        .and_then(|src| base.join(src.trim()).ok()),
                    external: src.is_some(),
                    state: FrameScriptState::Module,
                });
                continue;
            }
            if !is_classic_script(dom, node) {
                continue;
            }
            let external = dom.attribute(node, "src").ok().flatten().is_some();
            let (url, state) = if let Ok(Some(src)) = dom.attribute(node, "src") {
                let url = base.join(src.trim()).ok();
                let state = if let Some(url) = &url
                    && !src.trim().is_empty()
                    && network_permitted
                    && same_origin_http(url, &origin)
                    && self.pending_nested_fetches.len() < MAX_NESTED_FETCHES
                {
                    FrameScriptState::Waiting(self.queue_nested_fetch(
                        url,
                        NestedFetch::Script {
                            frame,
                            generation,
                            realm,
                        },
                    ))
                } else {
                    FrameScriptState::Failed
                };
                (url, state)
            } else {
                (None, FrameScriptState::Inline)
            };
            scripts.push_back(FrameScript {
                node,
                url,
                external,
                state,
            });
        }
        scripts.extend(modules);
        self.nested_scripts.insert(
            frame,
            FrameScriptQueue {
                generation,
                realm,
                scripts,
                waiting_module: false,
            },
        );
        self.schedule(InternalTask::FrameScripts { frame, generation });
    }

    pub(super) fn settle_nested_fetch(
        &mut self,
        dom: &mut Dom,
        id: u64,
        resource: NestedFetch,
        result: Result<FetchOutcome, String>,
    ) {
        self.sync_nested_contexts(dom);
        let network_permitted = self.nested_network_permitted(dom);
        match resource {
            NestedFetch::Document {
                frame,
                generation,
                url,
            } => {
                if !self.current_frame_generation(dom, frame, generation)
                    || !self.frames.contains_key(&frame)
                    || frame_restricted(dom, frame)
                    || self.realm_of_document(root_of(dom, frame)).is_none()
                {
                    return;
                }
                let owner = self.realm_of_node(dom, frame);
                let current = dom
                    .attribute(frame, "src")
                    .ok()
                    .flatten()
                    .and_then(|src| self.contexts[owner.0].base.join(src.trim()).ok());
                if current.as_ref() != Some(&url)
                    || dom.attribute(frame, "srcdoc").ok().flatten().is_some()
                {
                    // A stale completion cannot install the wrong document.
                    self.sync_nested_contexts(dom);
                    return;
                }
                let source = result
                    .ok()
                    .filter(|response| {
                        network_permitted
                            && (200..300).contains(&response.status)
                            && response.body.len() <= MAX_NESTED_RETAINED_SOURCE_BYTES
                            && frame_http_permitted(response)
                    })
                    .and_then(|response| decode_frame_html(&response));
                if let Some(source) = source {
                    let _ = self.install_frame_document(dom, frame, generation, &url, &source);
                } else {
                    self.frames.insert(frame, FrameState::Refused);
                    self.schedule(InternalTask::FrameLoad { frame, generation });
                }
            }
            NestedFetch::Script {
                frame,
                generation,
                realm,
            } => {
                if !self.current_frame_generation(dom, frame, generation)
                    || self.frames.get(&frame) != Some(&FrameState::Realm(realm))
                    || frame_restricted(dom, frame)
                {
                    return;
                }
                let retained = self
                    .nested_scripts
                    .values()
                    .flat_map(|queue| &queue.scripts)
                    .map(|script| match &script.state {
                        FrameScriptState::Ready(source) => source.len(),
                        _ => 0,
                    })
                    .fold(0usize, usize::saturating_add);
                let source = result
                    .ok()
                    .filter(|response| {
                        network_permitted
                            && (200..300).contains(&response.status)
                            && response.body.len() <= self.limits.max_source_bytes
                            && retained.saturating_add(response.body.len())
                                <= MAX_NESTED_RETAINED_SOURCE_BYTES
                            && script_http_permitted(response)
                    })
                    .and_then(|response| String::from_utf8(response.body).ok());
                let Some(queue) = self.nested_scripts.get_mut(&frame) else {
                    return;
                };
                let Some(script) = queue.scripts.iter_mut().find(|script| matches!(script.state, FrameScriptState::Waiting(waiting) if waiting == id)) else { return; };
                script.state = source.map_or(FrameScriptState::Failed, FrameScriptState::Ready);
                self.schedule(InternalTask::FrameScripts { frame, generation });
            }
        }
    }

    fn advance_frame_scripts(
        &mut self,
        dom: &mut Dom,
        frame: NodeId,
        generation: u64,
    ) -> Result<(), JsError> {
        if !self.current_frame_generation(dom, frame, generation) {
            return Ok(());
        }
        let Some(queue) = self.nested_scripts.get_mut(&frame) else {
            return Ok(());
        };
        let realm = queue.realm;
        if queue.generation != generation {
            return Ok(());
        }
        if self.frames.get(&frame) != Some(&FrameState::Realm(realm))
            || frame_restricted(dom, frame)
        {
            self.nested_scripts.remove(&frame);
            return Ok(());
        }
        if queue.waiting_module
            || matches!(
                queue.scripts.front().map(|script| &script.state),
                Some(FrameScriptState::Waiting(_))
            )
        {
            return Ok(());
        }
        let Some(script) = queue.scripts.pop_front() else {
            self.nested_scripts.remove(&frame);
            return self.finish_frame_scripts(dom, frame, generation, realm);
        };
        if matches!(&script.state, FrameScriptState::Module) {
            queue.waiting_module = true;
            let module = FrameModuleScript {
                frame,
                generation,
                realm,
                node: script.node,
                external: script.external,
            };
            let inline = (!script.external).then(|| text_content(dom, script.node));
            self.begin_frame_module(dom, module, script.url, inline);
            return Ok(());
        }
        self.with_realm(realm, |runtime| {
            let external = script.external;
            let failed_fetch = matches!(&script.state, FrameScriptState::Failed);
            let outcome = match script.state {
                FrameScriptState::Inline => {
                    let source = text_content(dom, script.node);
                    Some(runtime.execute_parser_script_with_phase(dom, &source, None, script.node))
                }
                FrameScriptState::Ready(source) => Some(runtime.execute_parser_script_with_phase(
                    dom,
                    &source,
                    script.url.as_ref().map(Url::as_str),
                    script.node,
                )),
                FrameScriptState::Failed => None,
                FrameScriptState::Waiting(_) | FrameScriptState::Module => {
                    unreachable!("not a ready classic script")
                }
            };
            if external
                && let Some(audit) = &mut runtime.nested_script_audit
                && let Some(url) = &script.url
            {
                let document = &runtime.contexts[realm.0].base;
                if audit.records.len() >= MAX_AUDIT_SCRIPT_RECORDS
                    || document.as_str().len() > MAX_AUDIT_SCRIPT_URL_BYTES
                    || url.as_str().len() > MAX_AUDIT_SCRIPT_URL_BYTES
                {
                    audit.truncated = true;
                } else {
                    // Record actual runtime return rather than mere transfer
                    // receipt or an optimistic script load event.
                    let (status, failure_phase, error_type) = match outcome.as_ref() {
                        None => ("fetch-failed", None, None),
                        Some((Ok(_), _)) => ("completed", None, None),
                        Some((Err(error), phase)) => {
                            let error_type = if *phase == Some("parse")
                                && error.kind() == crate::JsErrorKind::Syntax
                            {
                                Some("SyntaxError")
                            } else {
                                None
                            };
                            ("execution-error", *phase, error_type)
                        }
                    };
                    audit.records.push(NestedScriptAuditRecord {
                        document: document.clone(),
                        script: url.clone(),
                        status,
                        failure_phase,
                        error_type,
                    });
                }
            }
            drop(outcome);
            if external {
                // HTML fires script load after a successful transfer even if the
                // compiler or execution reported a distinct window error.
                let event_type = if failed_fetch { "error" } else { "load" };
                if let Ok(event) =
                    runtime.create_event_object(event_type, false, false, false, true)
                {
                    let _ =
                        runtime.dispatch_prepared_event(dom, script.node, event, event_type, false);
                }
            }
        });
        self.schedule(InternalTask::FrameScripts { frame, generation });
        Ok(())
    }

    pub(super) fn current_frame_module(
        &mut self,
        dom: &mut Dom,
        script: FrameModuleScript,
    ) -> bool {
        self.sync_nested_contexts(dom);
        self.current_frame_generation(dom, script.frame, script.generation)
            && self.frames.get(&script.frame) == Some(&FrameState::Realm(script.realm))
            && !frame_restricted(dom, script.frame)
    }

    pub(super) fn schedule_frame_module_finished(
        &mut self,
        script: FrameModuleScript,
        result: FrameModuleResult,
    ) {
        self.schedule(InternalTask::FrameModuleFinished { script, result });
    }

    fn finish_frame_module(
        &mut self,
        dom: &mut Dom,
        script: FrameModuleScript,
        result: &FrameModuleResult,
    ) -> Result<(), JsError> {
        if !self.current_frame_module(dom, script) {
            return Ok(());
        }
        let outcome = self.with_realm(script.realm, |runtime| {
            let event_type = match result {
                FrameModuleResult::Evaluated if script.external => Some("load"),
                FrameModuleResult::Evaluated => None,
                FrameModuleResult::Failed(error) if error.kind() == crate::JsErrorKind::Syntax => {
                    runtime.report_uncaught_error(dom, error);
                    script.external.then_some("load")
                }
                FrameModuleResult::Failed(_) => Some("error"),
            };
            if let Some(event_type) = event_type {
                let event = runtime.create_event_object(event_type, false, false, false, true)?;
                runtime.dispatch_prepared_event(dom, script.node, event, event_type, false)?;
            }
            Ok::<_, JsError>(())
        });
        if self.current_frame_module(dom, script)
            && let Some(queue) = self.nested_scripts.get_mut(&script.frame)
            && queue.generation == script.generation
        {
            queue.waiting_module = false;
            self.schedule(InternalTask::FrameScripts {
                frame: script.frame,
                generation: script.generation,
            });
        }
        outcome
    }

    /// The URL and source text of the document an iframe displays. `srcdoc`
    /// wins over `src`. A frame with neither, or whose `src` cannot be loaded,
    /// displays an empty document.
    fn frame_document_source(&mut self, dom: &Dom, frame: NodeId, base: &Url) -> (Url, String) {
        if let Ok(Some(srcdoc)) = dom.attribute(frame, "srcdoc") {
            return (
                Url::parse(ABOUT_SRCDOC).expect("constant URL"),
                srcdoc.to_owned(),
            );
        }
        if let Ok(Some(src)) = dom.attribute(frame, "src")
            && !src.trim().is_empty()
            && let Ok(url) = base.join(src.trim())
        {
            let source = self
                .document_loader
                .as_mut()
                .and_then(|loader| loader.load_text(&url))
                .unwrap_or_default();
            return (url, source);
        }
        (blank_url(), String::new())
    }

    /// Runs the classic scripts of a document, in document order, in the
    /// running realm. A script that fails reports to the window's error
    /// handlers, as it does on the page, and the next one still runs.
    fn run_document_scripts(&mut self, dom: &mut Dom, document: NodeId, base: &Url) {
        let mut scripts = Vec::new();
        collect_html_elements(dom, document, "script", &mut scripts);
        for script in scripts {
            if !is_classic_script(dom, script) {
                continue;
            }
            let source = match dom.attribute(script, "src") {
                Ok(Some(src)) if src.trim().is_empty() => None,
                Ok(Some(src)) => base
                    .join(src.trim())
                    .ok()
                    .and_then(|url| self.document_loader.as_mut()?.load_text(&url)),
                _ => Some(text_content(dom, script)),
            };
            if let Some(source) = source {
                let _ = self.execute_parser_script(dom, &source, None, script);
            }
        }
    }

    /// Fires `load` at an iframe, in the realm of the document that embeds it.
    fn fire_frame_load(
        &mut self,
        dom: &mut Dom,
        frame: NodeId,
        generation: u64,
    ) -> Result<(), JsError> {
        if !self.current_frame_generation(dom, frame, generation)
            || !self.frames.contains_key(&frame)
        {
            return Ok(());
        }
        self.frames_loading.remove(&frame);
        let owner = self.realm_of_node(dom, frame);
        self.with_realm(owner, |runtime| {
            let event = runtime.create_event_object("load", false, false, false, true)?;
            runtime.dispatch_prepared_event(dom, frame, event, "load", false)
        })?;
        Ok(())
    }

    /// Fires the page's `load` event at its window (HTML 8.1.7, "the end"). An
    /// embedding calls this once, after the page's own scripts have run; a `load`
    /// listener that is not run here is never run. `testharness.js` completes only
    /// after this event, so a page that never gets it never finishes.
    ///
    /// # Errors
    ///
    /// When the event dispatch fails, for example when a resource limit is reached.
    pub fn dispatch_page_load(&mut self, dom: &mut Dom) -> Result<(), JsError> {
        self.sync_nested_contexts(dom);
        self.pending_page_load = true;
        self.advance_waiting_load_events(dom)
    }

    /// Fires `load` at the window of `realm`, after its document's scripts ran.
    /// The legacy target override exposes the document, not a second invocation
    /// at the document.
    fn dispatch_window_load(&mut self, dom: &mut Dom, realm: RealmId) -> Result<(), JsError> {
        let Some(document) = self.contexts[realm.0].document else {
            return Ok(());
        };
        self.with_realm(realm, |runtime| {
            runtime.ensure_prelude(dom);
            runtime.sync_body_load_content(dom, realm, false)?;
            let event = runtime.create_event_object("load", false, false, false, true)?;
            runtime.dispatch_prepared_page_load(dom, document, event, realm)
        })?;
        Ok(())
    }

    /// Delivers a `message` event to the window of `target`.
    fn deliver_message(
        &mut self,
        dom: &mut Dom,
        target: RealmId,
        source: RealmId,
        data: JsValue,
        origin: String,
    ) -> Result<(), JsError> {
        let Some(_) = self.contexts[target.0].document else {
            return Ok(());
        };
        let source_window = self.realm.global_of(source);
        self.with_realm(target, |runtime| {
            let event = runtime.create_event_object("message", false, false, false, true)?;
            runtime.realm.set_property(event, "data".to_owned(), data);
            runtime
                .realm
                .set_property(event, "origin".to_owned(), JsValue::String(origin.into()));
            runtime
                .realm
                .set_property(event, "source".to_owned(), JsValue::Object(source_window));
            runtime.dispatch_at_target(dom, super::types::Stop::Window(target), event, "message")
        })?;
        Ok(())
    }

    /// `Window.prototype.postMessage(message, targetOrigin)` (HTML 9.4.3), with
    /// `receiver` the window it is called on. The message is cloned now, as the
    /// standard requires, and delivered as a task.
    pub(super) fn window_post_message(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self
            .realm_of_global(receiver)
            .ok_or_else(|| JsError::type_error("postMessage must be called on a window"))?;
        let message = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let target_origin = match arguments.get(1) {
            Some(JsValue::Object(options)) => {
                match self.realm.get_property(*options, "targetOrigin") {
                    Some(JsValue::Undefined) | None => "/".to_owned(),
                    Some(value) => value.to_js_string().to_lossy(),
                }
            }
            Some(value) => value.to_js_string().to_lossy(),
            None => "/".to_owned(),
        };
        // The caller's realm, not the callee's: `postMessage` is installed in the
        // realm of the window it posts to, and that realm is current while it runs.
        let source = self
            .caller_realms
            .last()
            .copied()
            .unwrap_or_else(|| self.realm.current_realm());
        let source_origin = self.origin_of(source);
        let delivered = match target_origin.as_str() {
            "*" => true,
            "/" => source_origin == self.origin_of(target),
            other => {
                // Anything else must be a URL, or the call throws (HTML 9.4.3 step 4).
                let url = Url::parse(other).map_err(|_| {
                    self.dom_exception(
                        DomExceptionName::Syntax,
                        format!("postMessage: {other:?} is not a valid targetOrigin"),
                    )
                })?;
                url.origin().ascii_serialization() == self.origin_of(target)
            }
        };
        if !delivered {
            return Ok(JsValue::Undefined);
        }
        let data = self.structured_clone_value(&message, &mut BTreeMap::new())?;
        self.schedule(InternalTask::PostMessage {
            target,
            source,
            data,
            origin: source_origin,
        });
        Ok(JsValue::Undefined)
    }

    /// The serialised origin of the document of `realm`.
    fn origin_of(&self, realm: RealmId) -> String {
        self.contexts[realm.0].origin.clone()
    }

    /// A trusted click may request one opener-free HTTP(S) tab. No `WindowProxy`
    /// is exposed across native tabs. Named window reuse remains unsupported.
    pub(super) fn window_open(
        &mut self,
        dom: &Dom,
        arguments: &[JsValue],
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let requested = match arguments.first() {
            None | Some(JsValue::Undefined | JsValue::Null) => "about:blank".to_owned(),
            Some(value) => value.to_js_string().to_lossy(),
        };
        let target = arguments
            .get(1)
            .map_or_else(String::new, |value| value.to_js_string().to_lossy());
        let same_tab = window_target_is_same_tab(&target);
        if !same_tab && (!self.can_open_tab || self.requested_tab.is_some()) {
            return Ok(JsValue::Null);
        }
        let base = self.reflection_base(dom).ok_or_else(|| {
            JsError::dom("window.open: the window has no document URL to resolve against")
        })?;
        let resolved = base.join(&requested).map_err(|error| {
            self.dom_exception(
                DomExceptionName::Syntax,
                format!("window.open: {requested:?} is not a valid URL: {error}"),
            )
        })?;
        if !same_tab {
            if matches!(resolved.scheme(), "https" | "http") {
                self.can_open_tab = false;
                self.requested_tab = Some(resolved);
            }
            return Ok(JsValue::Null);
        }
        self.pending_navigations.push(NavigationRequest {
            url: resolved.to_string(),
            replace: false,
        });
        // The same browsing context is the WindowProxy the caller already holds.
        Ok(JsValue::Object(receiver))
    }
}

/// Fetch only same-origin HTTP(S) resources until `WindowProxy` isolation and
/// opaque-origin sandboxing are implemented. Do not allow URL credentials.
fn same_origin_http(url: &Url, origin: &str) -> bool {
    matches!(url.scheme(), "http" | "https")
        && origin != "null"
        && url.origin().ascii_serialization() == origin
        && url.username().is_empty()
        && url.password().is_none()
}

fn frame_restricted(dom: &Dom, frame: NodeId) -> bool {
    ["sandbox", "csp"]
        .iter()
        .any(|name| dom.attribute(frame, name).ok().flatten().is_some())
}

fn has_frame_meta_csp(dom: &Dom) -> bool {
    let mut nodes = Vec::new();
    collect_html_elements(dom, dom.document(), "meta", &mut nodes);
    nodes.into_iter().any(|node| {
        dom.attribute(node, "http-equiv")
            .ok()
            .flatten()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("Content-Security-Policy"))
    })
}

fn frame_http_permitted(response: &FetchOutcome) -> bool {
    let mut document_type = false;
    let mut no_sniff = false;
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-security-policy") && !value.trim().is_empty() {
            return false;
        }
        if name.eq_ignore_ascii_case("x-frame-options")
            && !value.trim().eq_ignore_ascii_case("sameorigin")
        {
            return false;
        }
        if name.eq_ignore_ascii_case("content-disposition")
            && value
                .split(';')
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("attachment"))
        {
            return false;
        }
        if name.eq_ignore_ascii_case("x-content-type-options")
            && value
                .split(',')
                .any(|option| option.trim().eq_ignore_ascii_case("nosniff"))
        {
            no_sniff = true;
        }
        if name.eq_ignore_ascii_case("content-type") {
            let mime = value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            match mime.as_str() {
                "text/html" => document_type = true,
                "" | "unknown/unknown" | "application/unknown" | "*/*" => {}
                // Do not upgrade a declared inert/image/download MIME type to an
                // active document, even if its bytes happen to resemble HTML.
                _ => return false,
            }
        }
    }
    document_type || (!no_sniff && sniff_unknown_html(&response.body))
}

/// Positive HTML patterns in WHATWG MIME Sniffing §7.1. Only used for an
/// unknown supplied type in an allowed same-origin browsing context; never
/// infer from a URL extension or promote an explicitly non-HTML response.
fn sniff_unknown_html(body: &[u8]) -> bool {
    const HTML_PATTERNS: &[&[u8]] = &[
        b"<!DOCTYPE HTML",
        b"<HTML",
        b"<HEAD",
        b"<SCRIPT",
        b"<IFRAME",
        b"<H1",
        b"<DIV",
        b"<FONT",
        b"<TABLE",
        b"<A",
        b"<STYLE",
        b"<TITLE",
        b"<B",
        b"<BODY",
        b"<BR",
        b"<P",
        b"<!--",
    ];
    let header = &body[..body.len().min(1445)];
    let offset = header
        .iter()
        .position(|byte| !matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | b' '))
        .unwrap_or(header.len());
    let content = &header[offset..];
    HTML_PATTERNS.iter().any(|pattern| {
        content
            .get(..pattern.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(pattern))
            && content
                .get(pattern.len())
                .is_some_and(|byte| matches!(byte, b' ' | b'>'))
    })
}

fn decode_frame_html(response: &FetchOutcome) -> Option<String> {
    let charset = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, value)| {
            value.split(';').skip(1).find_map(|part| {
                let (name, value) = part.trim().split_once('=')?;
                name.trim()
                    .eq_ignore_ascii_case("charset")
                    .then(|| value.trim().trim_matches(['"', '\'']).to_owned())
            })
        });
    let options = render_html::HtmlDecodeOptions {
        transport_encoding_label: charset,
        ..Default::default()
    };
    render_html::decode_html_bytes(&response.body, &options)
        .ok()
        .map(|decoded| decoded.text)
}

fn script_http_permitted(response: &FetchOutcome) -> bool {
    response.headers.iter().any(|(name, value)| {
        if !name.eq_ignore_ascii_case("content-type") {
            return false;
        }
        let mime = value
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        matches!(
            mime.as_str(),
            "text/javascript"
                | "application/javascript"
                | "application/ecmascript"
                | "text/ecmascript"
                | "application/x-javascript"
        )
    })
}

fn blank_url() -> Url {
    Url::parse(ABOUT_BLANK).expect("constant URL")
}

/// Whether a `window.open` target names the browsing context that is already
/// displayed. This runtime has no second window, so only the explicit same-tab
/// keywords resolve to it.
fn window_target_is_same_tab(target: &str) -> bool {
    matches!(
        target.to_ascii_lowercase().as_str(),
        "_self" | "_top" | "_parent"
    )
}

/// Whether a document at `url` takes its origin and base URL from the document
/// that created it, rather than from `url`.
fn inherits_creator_origin(url: &Url) -> bool {
    matches!(url.as_str(), ABOUT_BLANK | ABOUT_SRCDOC)
}

/// The root of the tree that `node` is in.
fn root_of(dom: &Dom, node: NodeId) -> NodeId {
    let mut root = node;
    while let Some(parent) = dom.parent(root) {
        root = parent;
    }
    root
}

/// Whether `node` is an HTML element with `local_name`.
pub(super) fn is_html_element(dom: &Dom, node: NodeId, local_name: &str) -> bool {
    matches!(
        dom.node(node).map(render_dom::Node::kind),
        Some(NodeKind::Element(element))
            if element.namespace == Namespace::Html && element.local_name == local_name
    )
}

/// Appends every HTML element named `local_name` under `root`, in document order.
fn collect_html_elements(dom: &Dom, root: NodeId, local_name: &str, out: &mut Vec<NodeId>) {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if is_html_element(dom, node, local_name) {
            out.push(node);
        }
        if let Some(children) = dom.children(node) {
            pending.extend(children.iter().rev().copied());
        }
    }
}

fn is_parser_deferred_module(dom: &Dom, script: NodeId) -> bool {
    dom.attribute(script, "type")
        .ok()
        .flatten()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("module"))
        && dom.attribute(script, "async").ok().flatten().is_none()
}

/// A script element runs when it has no `type`, or a JavaScript one. Module
/// scripts are not run here.
fn is_classic_script(dom: &Dom, script: NodeId) -> bool {
    match dom.attribute(script, "type") {
        Ok(None) => true,
        Ok(Some(kind)) => matches!(
            kind.trim().to_ascii_lowercase().as_str(),
            "" | "text/javascript" | "application/javascript"
        ),
        Err(_) => false,
    }
}

fn text_content(dom: &Dom, node: NodeId) -> String {
    let mut text = String::new();
    for child in dom.children(node).unwrap_or_default() {
        if let Some(NodeKind::Text(data)) = dom.node(*child).map(render_dom::Node::kind) {
            text.push_str(data);
        }
    }
    text
}
