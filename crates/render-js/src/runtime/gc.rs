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
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::promise::PromiseState;
use crate::runtime::coroutine_run::Resume;
use crate::runtime::types::EnvironmentRecord;
use crate::runtime::types::JsMicrotask;
use crate::runtime::types::PromiseCapability;
use crate::runtime::types::TimerHandler;
use crate::value::{CollectionIndex, CollectionKind, ObjectHost};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::rc::Rc;

// Amortize the cost of marking intrinsics on small pages without reserving
// a fraction of the hard heap limit as permanent scratch space.
pub(super) const MIN_GC_HEADROOM: usize = 16 * 1024;

pub(super) fn gc_trace_enabled() -> bool {
    pub(super) static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("RENDER_JS_GC").is_ok())
}

pub(super) fn listener_values(
    entry: &super::types::ListenerMap,
) -> impl Iterator<Item = &ObjectId> {
    entry
        .values()
        .flatten()
        .flat_map(|listener| std::iter::once(&listener.callback).chain(listener.signal.iter()))
}

pub(super) fn mark_value(
    runtime: &JsRuntime,
    marked: &mut [bool],
    work: &mut Vec<ObjectId>,
    value: &JsValue,
) {
    if let JsValue::Object(object) = value {
        mark_object(runtime, marked, work, *object);
    }
}

pub(super) fn mark_object(
    runtime: &JsRuntime,
    marked: &mut [bool],
    work: &mut Vec<ObjectId>,
    object: ObjectId,
) {
    let Some(index) = runtime.realm.objects().live_slot(object) else {
        return;
    };
    if marked[index] {
        return;
    }
    marked[index] = true;
    // Host edges can also be recursive (e.g. a chain of nested Maps).
    // Trace them on the worklist, alongside properties and weak values.
    work.push(object);
}

pub(super) fn mark_environment(
    runtime: &JsRuntime,
    marked: &mut [bool],
    work: &mut Vec<ObjectId>,
    marked_environments: &mut BTreeSet<usize>,
    environment: &Rc<RefCell<EnvironmentRecord>>,
) {
    let identity = std::rc::Rc::as_ptr(environment) as usize;
    if !marked_environments.insert(identity) {
        return;
    }
    for binding in environment.borrow().bindings.values() {
        mark_value(runtime, marked, work, &binding.value);
    }
    // A `using` scope's resources are reachable only through its record until
    // the scope disposes them.
    for scope_resource in &environment.borrow().disposables {
        mark_value(runtime, marked, work, &scope_resource.resource.value);
        if let Some(method) = scope_resource.resource.method {
            mark_object(runtime, marked, work, method);
        }
    }
    // A `with` body's binding object is reachable only through its record.
    let with_object = environment.borrow().with_object;
    if let Some(object) = with_object {
        mark_object(runtime, marked, work, object);
    }
}

pub(super) fn mark_function(
    runtime: &JsRuntime,
    marked: &mut [bool],
    work: &mut Vec<ObjectId>,
    marked_environments: &mut BTreeSet<usize>,
    function_index: usize,
) {
    let Some(function) = runtime.functions.get(function_index) else {
        return;
    };
    if let Some(target) = function.lexical_new_target {
        mark_object(runtime, marked, work, target);
    }
    for environment in function.captured_environment.iter() {
        mark_environment(runtime, marked, work, marked_environments, environment);
    }
    // Class metadata keeps the home object and class constructor alive, and
    // the class body environment needed by field initializers.
    if let Some(class) = &function.class {
        if let Some(home) = class.home_object {
            mark_object(runtime, marked, work, home);
        }
        if let Some(constructor) = class.constructor_object {
            mark_object(runtime, marked, work, constructor);
        }
        for environment in &class.environment {
            mark_environment(runtime, marked, work, marked_environments, environment);
        }
    }
}

pub(super) fn mark_promise(
    runtime: &JsRuntime,
    marked: &mut [bool],
    work: &mut Vec<ObjectId>,
    promise_index: usize,
) {
    let Some(promise) = runtime.promises.get(promise_index) else {
        return;
    };
    match &promise.state {
        PromiseState::Fulfilled(value) | PromiseState::Rejected(value) => {
            mark_value(runtime, marked, work, value);
        }
        PromiseState::Pending => {}
    }
    for reaction in &promise.reactions {
        if let Some(handler) = reaction.on_fulfilled {
            mark_object(runtime, marked, work, handler);
        }
        if let Some(handler) = reaction.on_rejected {
            mark_object(runtime, marked, work, handler);
        }
        if let Some(capability) = &reaction.capability {
            mark_capability(runtime, marked, work, capability);
        }
    }
}

/// Trace the objects a reaction's capability keeps alive: a record's wrapper
/// (which in turn reaches its state) or a constructor's resolve and reject.
fn mark_capability(
    runtime: &JsRuntime,
    marked: &mut [bool],
    work: &mut Vec<ObjectId>,
    capability: &PromiseCapability,
) {
    match capability {
        PromiseCapability::Record { object, .. } => {
            mark_object(runtime, marked, work, *object);
        }
        PromiseCapability::Functions { resolve, reject } => {
            mark_object(runtime, marked, work, *resolve);
            mark_object(runtime, marked, work, *reject);
        }
    }
}

pub(super) fn mark_host(
    runtime: &JsRuntime,
    marked: &mut [bool],
    work: &mut Vec<ObjectId>,
    marked_environments: &mut BTreeSet<usize>,
    host: &ObjectHost,
) {
    match host {
        ObjectHost::SymbolInstance(_)
        | ObjectHost::Ordinary
        | ObjectHost::Array
        | ObjectHost::Arguments(None)
        | ObjectHost::Document(_)
        | ObjectHost::WindowProperties(_)
        | ObjectHost::DomImplementation(_)
        | ObjectHost::Node(_)
        | ObjectHost::ClassList(_)
        | ObjectHost::DataSet(_)
        | ObjectHost::CssStyleDeclaration(_)
        | ObjectHost::ComputedStyleDeclaration { .. }
        | ObjectHost::CssStyleSheet(_)
        | ObjectHost::ConstructedCssStyleSheet(_)
        | ObjectHost::CssStyleSheetConstructor
        | ObjectHost::CssRuleList(_)
        | ObjectHost::CssRule { .. }
        | ObjectHost::NativeFunction(_)
        | ObjectHost::Generator(_)
        | ObjectHost::AsyncResume { .. }
        | ObjectHost::ModuleNamespace(_)
        | ObjectHost::AsyncModuleStep { .. }
        | ObjectHost::ModuleNamespaceOf { .. }
        | ObjectHost::FrameModuleRejection { .. }
        | ObjectHost::ShadowRealmImportFulfilled { .. }
        | ObjectHost::ShadowRealmImportRejected
        | ObjectHost::AsyncGenerator(_)
        | ObjectHost::AsyncFromSyncValue { .. }
        | ObjectHost::PromiseConstructor
        | ObjectHost::ObjectConstructor
        | ObjectHost::FunctionConstructor(_)
        | ObjectHost::StringConstructor
        | ObjectHost::NumberConstructor
        | ObjectHost::BigIntConstructor
        | ObjectHost::BooleanConstructor
        | ObjectHost::DateConstructor
        | ObjectHost::SymbolConstructor
        | ObjectHost::ArrayConstructor
        | ObjectHost::StringPrimitive(_)
        | ObjectHost::NumberPrimitive(_)
        | ObjectHost::RawJson
        | ObjectHost::BigIntPrimitive(_)
        | ObjectHost::BooleanPrimitive(_)
        | ObjectHost::DateInstance(_)
        | ObjectHost::NamedNodeMap(_)
        | ObjectHost::LiveCollection { .. }
        | ObjectHost::StaticNodeList(_)
        | ObjectHost::Attr { .. }
        | ObjectHost::RegExp(_)
        | ObjectHost::RegExpConstructor
        | ObjectHost::EventConstructor
        | ObjectHost::Event { .. }
        | ObjectHost::DomConstructor
        | ObjectHost::DomNodeConstructor(_)
        | ObjectHost::DomParserConstructor
        | ObjectHost::DomParser
        | ObjectHost::RangeConstructor
        | ObjectHost::StaticRangeConstructor
        | ObjectHost::Range(_)
        | ObjectHost::Selection(_)
        | ObjectHost::ImageConstructor
        | ObjectHost::AudioConstructor
        | ObjectHost::IntersectionObserverConstructor
        | ObjectHost::MutationObserverConstructor
        | ObjectHost::ResizeObserverConstructor
        | ObjectHost::Location(_)
        | ObjectHost::ErrorConstructor(_)
        | ObjectHost::ErrorInstance
        | ObjectHost::DomExceptionConstructor
        | ObjectHost::DomException { .. }
        | ObjectHost::AggregateErrorConstructor
        | ObjectHost::SuppressedErrorConstructor
        | ObjectHost::DisposableStackConstructor(_)
        | ObjectHost::TemporalConstructor(_)
        | ObjectHost::Temporal(_)
        | ObjectHost::IntlConstructor(_)
        // WeakRef targets are intentionally not strong graph edges.
        | ObjectHost::WeakRefConstructor
        | ObjectHost::FinalizationRegistryConstructor
        | ObjectHost::WeakRef(_)
        | ObjectHost::CollectionConstructor(_)
        | ObjectHost::TypedArrayConstructor(_)
        | ObjectHost::DataViewConstructor
        | ObjectHost::ArrayBufferHost(_)
        | ObjectHost::ArrayBufferConstructor
        | ObjectHost::SharedArrayBufferConstructor
        | ObjectHost::TextDecoder { .. }
        | ObjectHost::TextEncoderConstructor
        | ObjectHost::TextDecoderConstructor
        | ObjectHost::UrlConstructor
        | ObjectHost::UrlSearchParamsConstructor
        | ObjectHost::UrlInstance(_)
        | ObjectHost::MediaSourceConstructor
        | ObjectHost::MediaSource
        | ObjectHost::SourceBuffer
        | ObjectHost::MediaTimeRanges(_)
        | ObjectHost::VideoConstructor
        | ObjectHost::XmlHttpRequestConstructor
        | ObjectHost::XmlHttpRequest(_)
        | ObjectHost::AbortControllerConstructor
        | ObjectHost::Storage
        | ObjectHost::FormDataConstructor
        | ObjectHost::FormData { .. }
        | ObjectHost::ResponseConstructor
        | ObjectHost::Response(_) => {}
        ObjectHost::AbortController(signal) => {
            mark_object(runtime, marked, work, *signal);
        }
        ObjectHost::AbortSignal { reason } => {
            mark_value(runtime, marked, work, reason);
        }
        ObjectHost::Blob { .. }
        | ObjectHost::BlobConstructor
        | ObjectHost::WorkerConstructor
        | ObjectHost::Worker(_)
        | ObjectHost::ProxyConstructor
        | ObjectHost::ShadowRealmConstructor
        | ObjectHost::ShadowRealm(_) => {}
        ObjectHost::Canvas(canvas) => match canvas {
            crate::runtime::builtins::canvas::CanvasObject::Context { canvas, .. } => {
                mark_object(runtime, marked, work, *canvas);
            }
            crate::runtime::builtins::canvas::CanvasObject::ImageData { data, .. } => {
                mark_object(runtime, marked, work, *data);
            }
            // A gradient names a host registry entry; it holds no objects.
            crate::runtime::builtins::canvas::CanvasObject::Constructor(_)
            | crate::runtime::builtins::canvas::CanvasObject::OffscreenCanvas(_)
            | crate::runtime::builtins::canvas::CanvasObject::Gradient(_) => {}
        },
        ObjectHost::WrappedFunction(target) => {
            mark_object(runtime, marked, work, *target);
        }
        ObjectHost::DisposableStack(state) => {
            // The resources, the throw completion of a pending `disposeAsync`
            // and the promise it resolves are the stack's own references.
            for resource in &state.resources {
                mark_value(runtime, marked, work, &resource.value);
                if let Some(method) = resource.method {
                    mark_object(runtime, marked, work, method);
                }
            }
            for completion in state.disposal.iter().filter_map(|d| d.completion.as_ref()) {
                mark_value(runtime, marked, work, completion);
            }
            if let Some(disposal) = &state.disposal {
                mark_promise(runtime, marked, work, disposal.promise);
            }
        }
        ObjectHost::DisposeAwaitResume { stack, .. } => {
            mark_object(runtime, marked, work, *stack);
        }
        ObjectHost::DynamicImportLinked { object, .. } => {
            mark_object(runtime, marked, work, *object);
        }
        ObjectHost::Arguments(Some(map)) => {
            // A mapped index reads its parameter, so the parameter record stays live.
            mark_environment(
                runtime,
                marked,
                work,
                marked_environments,
                map.environment(),
            );
        }
        ObjectHost::Proxy { target, handler } => {
            mark_object(runtime, marked, work, *target);
            if let Some(handler) = handler {
                mark_object(runtime, marked, work, *handler);
            }
        }
        ObjectHost::SourceBufferList { owner, .. } => {
            mark_object(runtime, marked, work, *owner);
        }
        ObjectHost::VideoElement(state) => {
            // Pending `play()` promises stay reachable until the media load
            // settles, mirroring the fetch-transfer target roots below.
            for play_promise in &state.pending_play_promises {
                mark_object(runtime, marked, work, play_promise.object);
            }
        }
        ObjectHost::ResponseHeaders { owner } => {
            mark_object(runtime, marked, work, *owner);
        }
        ObjectHost::Intl(value) => {
            use crate::runtime::builtins::intl::IntlValue;
            let bound = match value.as_ref() {
                IntlValue::Collator { bound_compare, .. } => *bound_compare,
                IntlValue::NumberFormat { bound_format, .. }
                | IntlValue::DateTimeFormat { bound_format, .. } => *bound_format,
                _ => None,
            };
            if let Some(function) = bound {
                mark_object(runtime, marked, work, function);
            }
        }
        ObjectHost::BoundFunction { receiver, .. } => {
            mark_object(runtime, marked, work, *receiver);
        }
        ObjectHost::TypedArray { buffer, .. } | ObjectHost::DataView { buffer, .. } => {
            // A view's `buffer` getter hands out its store's ArrayBuffer object,
            // so that object must stay alive while the view does.
            if let Some(object) = buffer.object() {
                mark_object(runtime, marked, work, object);
            }
        }
        ObjectHost::BoundCallable {
            target,
            receiver,
            arguments,
        } => {
            mark_object(runtime, marked, work, *target);
            mark_value(runtime, marked, work, receiver);
            for argument in arguments {
                mark_value(runtime, marked, work, argument);
            }
        }
        ObjectHost::UserFunction(index) | ObjectHost::ArrowFunction(index) => {
            mark_function(runtime, marked, work, marked_environments, *index);
        }
        ObjectHost::IntersectionObserver { callback, .. }
        | ObjectHost::ResizeObserver { callback, .. }
        | ObjectHost::MutationObserver { callback, .. } => {
            mark_object(runtime, marked, work, *callback);
        }
        ObjectHost::MediaQueryList { listeners, .. } => {
            for listener in listeners {
                mark_object(runtime, marked, work, *listener);
            }
        }
        ObjectHost::Promise(index) | ObjectHost::PromiseSettler { promise: index, .. } => {
            mark_promise(runtime, marked, work, *index);
        }
        ObjectHost::AsyncFromSyncIterator { iterator, next } => {
            mark_object(runtime, marked, work, *iterator);
            mark_object(runtime, marked, work, *next);
        }
        ObjectHost::AsyncFromSyncClose { iterator } => {
            mark_object(runtime, marked, work, *iterator);
        }
        ObjectHost::FinalizationRegistry { cleanup, cells, .. } => {
            mark_object(runtime, marked, work, *cleanup);
            for cell in cells {
                // Neither the target nor unregister token is a strong edge.
                mark_value(runtime, marked, work, &cell.held);
            }
        }
        ObjectHost::Collection { kind, entries, .. } if !kind.is_weak() => {
            for (key, value) in entries {
                mark_value(runtime, marked, work, key);
                mark_value(runtime, marked, work, value);
            }
        }
        ObjectHost::Collection { .. } => {} // Weak entries are handled below.
        ObjectHost::ArrayIterator {
            target: Some(target),
            ..
        } => {
            mark_object(runtime, marked, work, *target);
        }
        ObjectHost::ArrayIterator { target: None, .. } => {}
        ObjectHost::CollectionIterator {
            source:
                crate::value::IteratorSource::LiveCollection {
                    target: Some(target),
                    ..
                },
            ..
        } => {
            mark_object(runtime, marked, work, *target);
        }
        ObjectHost::CollectionIterator {
            source:
                crate::value::IteratorSource::Text(_)
                | crate::value::IteratorSource::LiveCollection { target: None, .. },
            ..
        } => {}
        ObjectHost::CollectionIterator {
            source: crate::value::IteratorSource::Snapshot(values),
            ..
        } => {
            for value in values.iter() {
                mark_value(runtime, marked, work, value);
            }
        }
        ObjectHost::RegExpStringIterator { matcher, .. } => {
            mark_object(runtime, marked, work, *matcher);
        }
        ObjectHost::IteratorHelper(state) => {
            for object in [
                state.source,
                state.source_next,
                state.callback,
                state.inner,
                state.inner_next,
            ]
            .into_iter()
            .flatten()
            {
                mark_object(runtime, marked, work, object);
            }
            for value in &state.buffer {
                mark_value(runtime, marked, work, value);
            }
        }
        ObjectHost::UrlSearchParams { owner, .. } => {
            if let Some(owner) = owner {
                mark_object(runtime, marked, work, *owner);
            }
        }
    }
}

impl JsRuntime {
    pub(super) fn ensure_heap_capacity(&mut self, additional: usize) -> Result<(), JsError> {
        self.ensure_heap_capacity_with_values(additional, &[])
    }

    /// An allocation may collect even when its would-be payload exists only
    /// in a Rust local. Root that payload on the collection path, leaving the
    /// normal non-collecting path free of per-value scans or root pushes.
    pub(super) fn ensure_heap_capacity_with_values(
        &mut self,
        additional: usize,
        values: &[JsValue],
    ) -> Result<(), JsError> {
        let occupied = self.realm.object_count();
        let requested = occupied.saturating_add(additional);
        if requested <= self.gc_threshold_objects {
            return Ok(());
        }
        // Reclaim garbage before failing: script batches load many bundles
        // into one shared realm, and every earlier evaluation's dead objects
        // would otherwise exhaust the heap permanently. The local payload
        // becomes reachable from its newly allocated container immediately.
        let mark = self.transient_roots.len();
        self.transient_roots
            .extend(values.iter().filter_map(|value| {
                if let JsValue::Object(object) = value {
                    Some(*object)
                } else {
                    None
                }
            }));
        self.collect_garbage_and_update_threshold();
        self.transient_roots.truncate(mark);
        if self.realm.object_count().saturating_add(additional) > self.limits.max_heap_objects {
            return Err(JsError::resource("JavaScript object heap limit exceeded"));
        }
        Ok(())
    }

    /// Collects only when the heap has grown past the threshold and then moves
    /// the threshold to leave headroom over the surviving live set.
    ///
    /// Script boundaries used to collect unconditionally. Once a page holds a
    /// large long-lived object graph (Baidu reaches ~136k live objects), every
    /// one of its later timer scripts paid a full mark-and-sweep that reclaimed
    /// almost nothing. The threshold makes that cost proportional to garbage
    /// produced instead of to the number of scripts run.
    pub(super) fn collect_garbage_if_due(&mut self) {
        if self.realm.object_count() > self.gc_threshold_objects {
            self.collect_garbage_and_update_threshold();
        }
    }

    fn collect_garbage_and_update_threshold(&mut self) {
        self.collect_garbage();
        let live = self.realm.object_count();
        // Only a growing live set needs more headroom. Growing the previous
        // threshold on each GC lets short-lived objects alone drive the arena
        // up to the hard limit, even when almost everything is reclaimed.
        let headroom = (live / 2).max(MIN_GC_HEADROOM.min(self.limits.max_heap_objects / 8));
        self.gc_threshold_objects = live
            .saturating_add(headroom)
            .min(self.limits.max_heap_objects);
    }

    /// Mark-reclaim dead object slots, keeping every live identity stable.
    ///
    /// Swept storage becomes reusable under a fresh generation. An old
    /// identity can never resolve to the new owner. Roots cover the realm, DOM
    /// wrapper identities, event listeners/handlers, timers, observers, queued
    /// microtasks, and the active variable/this stacks, and the mark walks
    /// property values, prototypes, closures' captured environments, promise
    /// settlements, and bound-callable receivers/arguments.
    pub fn collect_garbage(&mut self) -> usize {
        let total = self.realm.objects().len();
        if total == 0 {
            return 0;
        }
        let mut marked = vec![false; total];
        let mut work: Vec<ObjectId> = Vec::new();
        let mut marked_environments: BTreeSet<usize> = BTreeSet::new();
        for root in self.realm.gc_identity_roots() {
            mark_object(self, &mut marked, &mut work, root);
        }
        // Global lexical values do not live on the rooted Window object.
        // Every realm's declarative environment roots its own live bindings.
        for binding in self
            .global_bindings
            .iter()
            .flat_map(|record| record.values())
        {
            if let super::types::GlobalBinding::Lexical(binding) = binding {
                mark_value(self, &mut marked, &mut work, &binding.value);
            }
        }
        for value in &self.new_target_stack {
            mark_value(self, &mut marked, &mut work, value);
        }
        for root in &self.kept_weak_objects {
            mark_object(self, &mut marked, &mut work, *root);
        }
        for root in &self.transient_roots {
            mark_object(self, &mut marked, &mut work, *root);
        }
        if let Some(error) = self.last_escaped_error {
            mark_object(self, &mut marked, &mut work, error);
        }
        for listeners in self.event_listeners.values().flat_map(listener_values) {
            mark_object(self, &mut marked, &mut work, *listeners);
        }
        for entry in &self.performance_entries {
            mark_object(self, &mut marked, &mut work, *entry);
        }
        for root in &self.external_microtask_roots {
            mark_object(self, &mut marked, &mut work, *root);
        }
        for (event, flags) in &self.event_flags {
            mark_object(self, &mut marked, &mut work, *event);
            for step in &flags.path {
                for id in [step.object, step.target].into_iter().chain(step.related) {
                    mark_object(self, &mut marked, &mut work, id);
                }
            }
        }
        for worker in self.workers.values() {
            // A running worker stays alive until it terminates, even when the
            // page drops its `Worker` object: its queued messages and the
            // object's listeners are still live.
            mark_object(self, &mut marked, &mut work, worker.object);
            for value in &worker.queue {
                mark_value(self, &mut marked, &mut work, value);
            }
        }
        for context in self.canvas_contexts.values() {
            mark_object(self, &mut marked, &mut work, *context);
        }
        for handler in self.event_handlers.values().flat_map(BTreeMap::values) {
            mark_object(self, &mut marked, &mut work, *handler);
        }
        for handler in self.window_event_handlers.iter().flat_map(listener_values) {
            mark_object(self, &mut marked, &mut work, *handler);
        }
        for task in self.internal_tasks.values() {
            let data = match task {
                super::nested::InternalTask::PostMessage { data, .. }
                | super::nested::InternalTask::WorkerMessage { data, .. }
                | super::nested::InternalTask::WorkerPageMessage { data, .. } => data,
                super::nested::InternalTask::FinalizationCleanup { registry } => {
                    mark_object(self, &mut marked, &mut work, *registry);
                    continue;
                }
                super::nested::InternalTask::FrameModuleFinished {
                    result: super::nested::FrameModuleResult::Failed(error),
                    ..
                } => {
                    if let Some(value) = error.thrown_value() {
                        mark_value(self, &mut marked, &mut work, value);
                    }
                    continue;
                }
                super::nested::InternalTask::FrameModuleFinished { .. }
                | super::nested::InternalTask::WorkerLoad { .. }
                | super::nested::InternalTask::LoadFrame { .. }
                | super::nested::InternalTask::FrameLoad { .. }
                | super::nested::InternalTask::FrameScripts { .. }
                | super::nested::InternalTask::FinishPageLoad => continue,
            };
            if let JsValue::Object(object) = data {
                mark_object(self, &mut marked, &mut work, *object);
            }
        }
        for timer in self.timers.values() {
            if let TimerHandler::Callback(callback) = timer.handler {
                mark_object(self, &mut marked, &mut work, callback);
            }
            for argument in &timer.arguments {
                mark_value(self, &mut marked, &mut work, argument);
            }
        }
        // An `Atomics.waitAsync` promise stays reachable until its waiter is
        // notified or times out, whether or not the script still holds it.
        for waiter in &self.atomics_waiters {
            mark_object(self, &mut marked, &mut work, waiter.promise_object);
        }
        for observer in &self.intersection_observers {
            mark_object(self, &mut marked, &mut work, *observer);
        }
        for observer in &self.mutation_observers {
            mark_object(self, &mut marked, &mut work, *observer);
        }
        for observer in &self.resize_observers {
            mark_object(self, &mut marked, &mut work, *observer);
        }
        for root in self.media_source_registry.roots() {
            mark_object(self, &mut marked, &mut work, root);
        }
        // Pending network transfers keep their promise or XHR object alive so
        // a late settle still reaches registered reactions and callbacks.
        for state in self.dom_video_states.values() {
            for promise in &state.pending_play_promises {
                mark_object(self, &mut marked, &mut work, promise.object);
            }
        }
        for target in self.pending_fetch_targets.values() {
            mark_object(self, &mut marked, &mut work, *target);
        }
        // The same lifetime rule for asynchronous dynamic imports: their
        // promise object must survive until the embedding resolves or rejects.
        for target in self.pending_module_targets.values() {
            mark_object(self, &mut marked, &mut work, *target);
        }
        for load in self.child_module_loads.values() {
            if let super::module::ChildModuleLoad::ParseError(reason) = load {
                mark_value(self, &mut marked, &mut work, reason);
            }
        }
        // A pending promise's reaction list is the only reference to the
        // `AsyncResume` callback that continues an async function. The promise
        // object itself can be unreachable after `await` while a host transfer
        // still holds the promise by index (the awaited promise of an async
        // helper is the common shape), so trace the reactions directly. A
        // settled promise has already drained this list in `resolve_promise`.
        for index in 0..self.promises.len() {
            let Some(record) = self.promises.get(index) else {
                continue;
            };
            if matches!(record.state, PromiseState::Pending) && !record.reactions.is_empty() {
                mark_promise(self, &mut marked, &mut work, index);
            }
        }
        for microtask in &self.pending_microtasks[self.microtask_cursor..] {
            match microtask {
                JsMicrotask::Callback(callback) => {
                    mark_object(self, &mut marked, &mut work, *callback);
                }
                // A queued close event names a node, which the DOM keeps
                // alive; there is no object reference to mark.
                JsMicrotask::DialogClosed(_) | JsMicrotask::MediaElementEvent(_, _) => {}
                JsMicrotask::ObjectEvent(observer, _)
                | JsMicrotask::MediaSourceVideoEvent(observer, _, _)
                | JsMicrotask::MediaSourcePlaying(observer, _)
                | JsMicrotask::MediaSourceEvent(observer, _)
                | JsMicrotask::MediaSourceAppend(observer)
                | JsMicrotask::IntersectionObserver(observer)
                | JsMicrotask::ResizeObserver(observer)
                | JsMicrotask::MutationObserver(observer)
                | JsMicrotask::MediaQueryListChange(observer) => {
                    mark_object(self, &mut marked, &mut work, *observer);
                }
                JsMicrotask::PromiseReaction {
                    handler,
                    argument,
                    fulfilled: _,
                    capability,
                } => {
                    if let Some(callback) = handler {
                        mark_object(self, &mut marked, &mut work, *callback);
                    }
                    mark_value(self, &mut marked, &mut work, argument);
                    if let Some(capability) = capability {
                        mark_capability(self, &mut marked, &mut work, capability);
                    }
                }
            }
        }
        for record in self.modules.iter().flat_map(BTreeMap::values) {
            mark_environment(
                self,
                &mut marked,
                &mut work,
                &mut marked_environments,
                &record.environment,
            );
            if let Some(namespace) = record.namespace {
                mark_object(self, &mut marked, &mut work, namespace);
            }
            if let Some(value) = record
                .evaluation_error
                .as_ref()
                .and_then(JsError::thrown_value)
            {
                mark_value(self, &mut marked, &mut work, value);
            }
            if let Some(promise) = record.top_level_capability {
                mark_promise(self, &mut marked, &mut work, promise);
            }
        }
        // A suspended generator or async function is kept alive by its saved
        // scope chain, which also holds the hidden bindings that stand in for
        // its registers. (A running one is covered by `self.environment`.)
        for coroutine in self.coroutines.iter().flatten() {
            for environment in &coroutine.environment {
                mark_environment(
                    self,
                    &mut marked,
                    &mut work,
                    &mut marked_environments,
                    environment,
                );
            }
        }
        // Queued async generator requests keep their promises and resumption
        // values alive until they are settled.
        for generator in self.async_generators.values() {
            for request in &generator.queue {
                let (Resume::Next(value) | Resume::Throw(value) | Resume::Return(value)) =
                    &request.completion;
                mark_value(self, &mut marked, &mut work, value);
                mark_promise(self, &mut marked, &mut work, request.promise);
            }
        }
        // Collecting mid-execution must also treat the active scopes as
        // roots; between scripts these are empty.
        for scope in self
            .environment
            .iter()
            .chain(self.suspended_environments.iter().flatten())
        {
            mark_environment(
                self,
                &mut marked,
                &mut work,
                &mut marked_environments,
                scope,
            );
        }
        let mut weak_collections = Vec::new();
        let mut finalization_registries = Vec::new();
        // WeakMap entries are ephemerons: reaching the map alone does not
        // make its keys live. If we see the map first, defer a value until
        // its key is reached elsewhere. This solves chains across multiple
        // maps in a single worklist walk, including values that reveal maps.
        let mut waiting = HashMap::<ObjectId, usize>::new();
        let mut deferred = Vec::<(ObjectId, Option<usize>)>::new();
        while let Some(object) = work.pop() {
            let Some(current) = self.realm.object(object) else {
                continue;
            };
            if matches!(current.host, ObjectHost::FinalizationRegistry { .. }) {
                finalization_registries.push(object);
            }
            if !waiting.is_empty() {
                let mut cursor = waiting.remove(&object);
                while let Some(index) = cursor {
                    let (value, next) = deferred[index];
                    cursor = next;
                    mark_object(self, &mut marked, &mut work, value);
                }
            }
            if let ObjectHost::Collection { kind, entries, .. } = &current.host
                && kind.is_weak()
            {
                weak_collections.push(object);
                if *kind == CollectionKind::WeakMap {
                    for (key, value) in entries {
                        let JsValue::Object(value) = value else {
                            continue;
                        };
                        // Symbol keys are reference-counted primitives outside
                        // this arena. Conservatively keep their values.
                        if let JsValue::Object(key) = key {
                            let Some(slot) = self.realm.objects().live_slot(*key) else {
                                continue;
                            };
                            if !marked[slot] {
                                if key != value {
                                    let previous = waiting.insert(*key, deferred.len());
                                    deferred.push((*value, previous));
                                }
                                continue;
                            }
                        }
                        mark_object(self, &mut marked, &mut work, *value);
                    }
                }
            } else {
                mark_host(
                    self,
                    &mut marked,
                    &mut work,
                    &mut marked_environments,
                    &current.host,
                );
                if matches!(
                    current.host,
                    ObjectHost::MediaSource | ObjectHost::SourceBuffer
                ) {
                    for reference in self.media_source_registry.references(object) {
                        mark_object(self, &mut marked, &mut work, reference);
                    }
                }
            }
            if let Some(prototype) = current.prototype() {
                mark_object(self, &mut marked, &mut work, prototype);
            }
            if let Some(map) = self.object_event_listeners.get(&object) {
                for id in listener_values(map) {
                    mark_object(self, &mut marked, &mut work, *id);
                }
            }
            current.visit_property_object_references(|id| {
                mark_object(self, &mut marked, &mut work, id);
            });
        }
        drop(waiting);
        drop(deferred);
        self.remove_dead_weak_keys(&weak_collections, &marked);

        // Listener closures may refer back to their target. Only a reachable
        // target keeps the records alive.
        self.object_event_listeners.retain(|object, _| {
            self.realm
                .objects()
                .live_slot(*object)
                .is_some_and(|slot| marked[slot])
        });
        self.media_source_registry.retain_marked(|object| {
            self.realm
                .objects()
                .live_slot(object)
                .is_some_and(|slot| marked[slot])
        });
        self.active_standalone_media.retain(|object| {
            self.realm
                .objects()
                .live_slot(*object)
                .is_some_and(|slot| marked[slot])
        });
        let before = self.realm.object_count();
        let reclaimed = self.realm.sweep_unmarked(
            &marked,
            |index| {
                self.coroutine_code.remove(&index);
                self.functions.release(index);
            },
            |index| self.regexes.release(index),
        );
        // The ephemeron fixed point and sweep are complete: generational
        // identities cannot alias a replacement object's slot, and dead object
        // properties have released their reference-counted symbol payloads.
        self.queue_dead_finalizations(finalization_registries);
        if gc_trace_enabled() {
            eprintln!(
                "render-core js gc: reclaimed {reclaimed} of {before} live objects (heap now {})",
                self.realm.object_count()
            );
        }
        reclaimed
    }

    fn remove_dead_weak_keys(&mut self, collections: &[ObjectId], marked: &[bool]) {
        let mut keep = Vec::new();
        for &object in collections {
            let Some(ObjectHost::Collection { entries, .. }) = self.realm.host_ref(object) else {
                continue;
            };
            keep.clear();
            keep.extend(entries.iter().map(|(key, _)| {
                match key {
                    JsValue::Object(key) => self
                        .realm
                        .objects()
                        .live_slot(*key)
                        .is_some_and(|slot| marked[slot]),
                    _ => true,
                }
            }));
            if !keep.contains(&false) {
                continue;
            }
            if let Some(ObjectHost::Collection { entries, index, .. }) = self.realm.host_mut(object)
            {
                let mut live = keep.iter();
                entries.retain(|_| *live.next().expect("one mark per weak entry"));
                if entries.len() < entries.capacity() / 4 {
                    entries.shrink_to_fit();
                }
                *index = CollectionIndex::build(entries);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BTreeMap, JsError, JsRuntime, JsValue};
    use render_html::parse_document;

    #[test]
    fn accessors_share_their_bindings_without_retaining_temporary_objects() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r#"
                    var descriptor, args, state = {count: 40};
                    function observe(object, key) {
                        var old = Object.getOwnPropertyDescriptor(object, key);
                        descriptor = old;
                        args = arguments;
                        let value = old.value;
                        Object.defineProperty(object, key, {
                            get: function() { return value; },
                            set: function(next) { value = next; }
                        });
                    }
                    observe(state, "count");
                "#,
            )
            .expect("install shared accessors");
        let discarded = ["args", "descriptor"].map(|key| {
            let Some(JsValue::Object(object)) = runtime.realm.global(key) else {
                panic!("missing temporary object {key}");
            };
            assert!(runtime.realm.set_global(key, JsValue::Null));
            object
        });
        runtime.collect_garbage();
        for object in discarded {
            assert!(runtime.realm.object(object).is_none());
        }
        assert_eq!(
            runtime
                .execute(&mut dom, "state.count += 2; state.count")
                .expect("getter and setter still share their mutable binding")
                .value,
            JsValue::Number(42.0)
        );
    }

    #[test]
    fn mapped_arguments_and_nested_lexical_lookups_survive_caller_return() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r#"
                    function mapped(x, y) {
                        var y;
                        return [arguments, () => x, n => x = n];
                    }
                    function outer() {
                        var name = "n", shared = 4, fallback = 5, data = {n: 6};
                        function nested() {
                            return ({[name]: n = fallback} = data) => ++shared + n;
                        }
                        return [nested, () => arguments[0], () => this.name];
                    }
                    function dynamic() {
                        var captured = 13;
                        return () => () => eval("captured");
                    }
                    function makeWith() {
                        var captured = 14;
                        with ({}) { return function() { return captured; }; }
                    }
                    function throwing() {
                        const secret = 15;
                        throw () => secret;
                    }
                    var m = mapped(1, 2), c = outer.call({name: "abc"}, 11);
                    var d = dynamic(), w = makeWith(), escaped;
                    try { throwing(); } catch (fn) { escaped = fn; }
                "#,
            )
            .expect("create escaping functions");
        runtime.collect_garbage();
        let result = runtime
            .execute(
                &mut dom,
                r#"
                    m[0][0] = 9;
                    var a = m[1]();
                    m[2](10);
                    [a, m[0][0], m[0][1], c[0]()(), c[0]()({}), c[1](), c[2](),
                     d()(), w(), escaped()].join(",");
                "#,
            )
            .expect("access captured state after collection");
        assert_eq!(
            result.value,
            JsValue::String("9,10,2,11,11,11,abc,13,14,15".into())
        );
    }

    #[test]
    fn escaped_exception_constructor_lookup_is_real_and_rooted_until_next_execution() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let error = runtime
            .execute(
                &mut dom,
                r"
            var reads = 0;
            throw new Proxy({}, {get(target, name) {
                if (name === 'constructor') {
                    reads++;
                    const constructor = function Sentinel() {};
                    Object.defineProperty(constructor, 'name', {get() { reads++; return 'Sentinel'; }});
                    return constructor;
                }
            }});
        ",
            )
            .expect_err("explicit thrown proxy");
        let Some(JsValue::Object(object)) = error.thrown_value() else {
            panic!("thrown object");
        };
        // No constructor read while reporting the exception to the host.
        assert_eq!(runtime.realm.global("reads"), Some(JsValue::Number(0.0)));
        runtime.collect_garbage();
        assert!(runtime.realm.object(*object).is_some());
        assert_eq!(
            runtime.error_constructor_name(&mut dom, &error).as_deref(),
            Some("Sentinel")
        );
        assert_eq!(runtime.realm.global("reads"), Some(JsValue::Number(2.0)));
        runtime.execute(&mut dom, "0;").unwrap();
        runtime.collect_garbage();
        assert!(runtime.realm.object(*object).is_none());

        let error = runtime
            .execute(&mut dom, "throw new RangeError('wrong')")
            .unwrap_err();
        assert_eq!(
            runtime.error_constructor_name(&mut dom, &error).as_deref(),
            Some("RangeError")
        );
        let error = runtime.execute(&mut dom, "throw 42").unwrap_err();
        assert_eq!(runtime.error_constructor_name(&mut dom, &error), None);
        let error = runtime
            .execute(&mut dom, "throw {get constructor() { throw 1; }}")
            .unwrap_err();
        assert_eq!(runtime.error_constructor_name(&mut dom, &error), None);
        assert_eq!(
            runtime.error_constructor_name(&mut dom, &JsError::resource("host aborted")),
            None
        );
    }

    fn install_force_pattern_collection(runtime: &mut JsRuntime) {
        let global = runtime.realm.global_object();
        runtime.define_host_function(global, "forceGC", |runtime, _, _| {
            let garbage = runtime.realm.create_object(None);
            runtime.collect_garbage();
            assert!(
                runtime.realm.object(garbage).is_none(),
                "the hook actually collected"
            );
            Ok(JsValue::Undefined)
        });
    }

    #[test]
    fn captured_pattern_key_survives_collection_while_default_is_suspended() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        install_force_pattern_collection(&mut runtime);
        runtime
            .execute(
                &mut dom,
                r"
            var target={};
            function makeKey(){return {name:'answer',toString(){forceGC();return this.name}}}
            function* g(){[target[makeKey()]=yield 'default']=[undefined]}
            var it=g(), first=it.next();
        ",
            )
            .unwrap();
        assert_eq!(
            runtime.execute(&mut dom, "first.value").unwrap().value,
            JsValue::String("default".into())
        );
        runtime.collect_garbage();
        assert_eq!(
            runtime
                .execute(&mut dom, "it.next(42);target.answer")
                .unwrap()
                .value,
            JsValue::Number(42.0)
        );
        assert_eq!(runtime.transient_roots, []);
    }

    #[test]
    fn pattern_close_preserves_fresh_thrown_object_during_forced_collection() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        install_force_pattern_collection(&mut runtime);
        let value = runtime
            .execute(
                &mut dom,
                r"
            var target={}, closes=0, steps=0, result;
            var inner={ [Symbol.iterator](){return this},
                next(){steps++;return {done:false,value:1}},
                return(){closes++;forceGC();throw {replacement:1}}
            };
            function* g(){[target[(yield 'key',(()=>{throw {tag:77}})())]]=inner}
            var it=g();it.next();
            try{it.next()}catch(e){result=e.tag}
            [result,closes,steps,it.next().done].join(',')
        ",
            )
            .unwrap()
            .value;
        assert_eq!(value, JsValue::String("77,1,0,true".into()));
        assert_eq!(runtime.transient_roots, []);
    }

    #[test]
    fn async_iterator_close_keeps_pending_throw_across_await_and_forced_collection() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        install_force_pattern_collection(&mut runtime);
        runtime
            .execute(
                &mut dom,
                r"
            var result, closes=0;
            var inner={ [Symbol.asyncIterator](){return this},
                next(){return Promise.resolve({done:false,value:1})},
                return(){
                    closes++;
                    return Promise.resolve().then(()=>{forceGC();throw {replacement:1}})
                }
            };
            async function f(){for await(const x of inner){throw {tag:88}}}
            f().catch(e=>{result=e.tag});
        ",
            )
            .unwrap();
        while let Some(task) = runtime.take_next_microtask() {
            runtime.invoke_microtask(&mut dom, task).unwrap();
        }
        let actual = runtime
            .execute(&mut dom, "[result,closes].join(',')")
            .unwrap()
            .value;
        assert_eq!(actual, JsValue::String("88,1".into()));
        assert_eq!(runtime.transient_roots, []);
    }

    #[test]
    fn module_evaluation_error_retains_original_thrown_object_across_collection() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let script = crate::CompiledScript::compile_module(
            "throw new EvalError('module failed');",
            &crate::RuntimeLimits::default(),
        )
        .unwrap();
        runtime
            .declare_module("failed", &script, BTreeMap::new())
            .unwrap();
        let error = runtime.evaluate_module(&mut dom, "failed").unwrap_err();
        let Some(JsValue::Object(object)) = error.thrown_value() else {
            panic!("module threw an object");
        };
        runtime.execute(&mut dom, "0;").unwrap();
        runtime.collect_garbage();
        assert!(runtime.realm.object(*object).is_some());
        let cached = runtime.module_evaluation_error("failed").unwrap();
        assert_eq!(cached.thrown_value(), error.thrown_value());
        assert_eq!(
            runtime.error_constructor_name(&mut dom, &cached).as_deref(),
            Some("EvalError")
        );
    }

    #[test]
    fn repeated_collections_reuse_slots_and_reject_stale_handles() {
        let dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime.collect_garbage();
        let baseline = runtime.realm.object_count();
        let slots = runtime.realm.objects().len();
        let stale = runtime.realm.create_object(None);
        let slot = runtime.realm.objects().live_slot(stale);
        assert!(slot.is_some());
        assert_eq!(runtime.collect_garbage(), 1);
        runtime.transient_roots.push(stale);
        for _ in 0..32 {
            let current = runtime.realm.create_object(None);
            assert_ne!(current, stale);
            assert_eq!(runtime.realm.objects().live_slot(current), slot);
            assert!(runtime.realm.object(stale).is_none());
            assert!(runtime.realm.object_mut(stale).is_none());
            for _ in 1..128 {
                runtime.realm.create_object(None);
            }
            assert_eq!(runtime.collect_garbage(), 128);
            assert_eq!(runtime.realm.object_count(), baseline);
            assert!(runtime.realm.objects().len() <= slots + 128);
        }
        let survivor = runtime.realm.create_object(None);
        assert!(
            runtime
                .realm
                .set_property_str(survivor, "n", JsValue::Number(42.0))
        );
        assert!(
            runtime
                .realm
                .set_global("survivor", JsValue::Object(survivor))
        );
        runtime.realm.create_realm();
        runtime.collect_garbage();
        assert_eq!(
            runtime.realm.get_property(survivor, "n"),
            Some(JsValue::Number(42.0))
        );
        assert_eq!(
            runtime.realm.objects().iter().count(),
            runtime.realm.object_count()
        );
    }

    #[test]
    fn a_replaced_global_cannot_orphan_the_literal_prototype() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(&mut dom, "Array = null;")
            .expect("replace Array");
        runtime.collect_garbage();
        let value = runtime
            .execute(&mut dom, "[1, 2].join('-')")
            .expect("array literal");
        assert_eq!(value.value, JsValue::String("1-2".into()));
    }

    #[test]
    fn timer_and_microtask_entry_collect_with_live_arguments() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                "var sum = 0; setTimeout(arg => {sum += arg.n}, 0, {n: 12});
             Promise.resolve({n: 30}).then(arg => {sum += arg.n});",
            )
            .expect("queue a timeout and a promise reaction");
        let junk = runtime.realm.create_object(None);
        runtime.gc_threshold_objects = 0;
        runtime.fire_timer(&mut dom, 1).expect("timer runs");
        assert!(runtime.realm.object(junk).is_none());
        let task = runtime.take_next_microtask().expect("reaction");
        let junk = runtime.realm.create_object(None);
        runtime.gc_threshold_objects = 0;
        runtime
            .invoke_microtask(&mut dom, task)
            .expect("reaction runs");
        assert!(runtime.realm.object(junk).is_none());
        assert_eq!(runtime.realm.global("sum"), Some(JsValue::Number(42.0)));
    }

    /// Force a collection inside a getter, executor or callback while its
    /// caller is still building the return value. The temporary object proves
    /// that a collection actually happened during the operation.
    fn run_collecting_expression(expression: &str) -> JsValue {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r"
                function churn() {
                    for (var i = 0; i < 96; i++) { var tmp = {i: i}; }
                }
                function src() {
                    var a = [3, 4];
                    Object.defineProperty(a, '0', {
                        get() { churn(); return 3; }, configurable: true
                    });
                    return a;
                }
                function iterable() {
                    var first = true;
                    return {
                        [Symbol.iterator]() { return this; },
                        next() {
                            if (!first) return { done: true };
                            first = false;
                            return { get done() { churn(); return false; }, value: 42 };
                        }
                    };
                }
                var result;
                ",
            )
            .unwrap();
        let garbage = runtime.realm.create_object(None);
        runtime.gc_threshold_objects = runtime.realm.object_count() + 48;
        runtime
            .execute(&mut dom, expression)
            .unwrap_or_else(|e| panic!("{expression}: {e:?}"));
        while let Some(task) = runtime.take_next_microtask() {
            runtime.invoke_microtask(&mut dom, task).unwrap();
        }
        assert!(runtime.realm.object(garbage).is_none(), "{expression}");
        assert!(runtime.transient_roots.is_empty(), "{expression}");
        runtime.realm.global("result").unwrap()
    }

    #[test]
    fn constructor_and_call_arguments_survive_later_callbacks_and_gc() {
        for source in [
            // Direct and spread argument evaluation, with a fresh temporary
            // object that has no heap owner except the native argument list.
            r"result = new (function(a,b) { this.answer=a.x+b; })({x:40}, (churn(),2)).answer;",
            r"var source = { [Symbol.iterator]() {
                let first=true;
                return { next() { if (!first) return {done:true}; first=false; return {done:false,value:{x:40}}; } };
            } };
            result = new (function(a,b) { this.answer=a.x+b; })(...source,(churn(),2)).answer;",
            // A later array-like getter can collect values returned from an
            // earlier getter. The list object itself does not own these values.
            r"result = Reflect.construct(function(a,b){this.answer=a.x+b;}, {
                length:2, get 0(){return {x:40};}, get 1(){churn();return 2;}
            }).answer;",
            r"result = Reflect.apply((a,b)=>a.x+b, null, {
                length:2, get 0(){return {x:40};}, get 1(){churn();return 2;}
            });",
            r"result = (function(a,b){return a.x+b;}).apply(null, {
                length:2, get 0(){return {x:40};}, get 1(){churn();return 2;}
            });",
            // Arguments returned by a native list must stay rooted through
            // an observable NewTarget.prototype getter, past list collection.
            r"var target = new Proxy(function(){}, {
                get(t,k,r){ if(k==='prototype') churn(); return Reflect.get(t,k,r); }
            });
            result = Reflect.construct(function(a){this.answer=a.x;},
                {length:1,get 0(){return {x:42};}},target).answer;",
            // super() and tagged template sites use the same argument evaluator.
            r"var Parent=class{constructor(a,b){this.answer=a.x+b;}};
            var Child=class extends Parent{constructor(){super({x:40}, (churn(),2));}};
            result=new Child().answer;",
            r"result = (function(strings,a,b){return strings.raw[0]==='start' ? a.x+b : -1;})`start${{x:40}}${(churn(),2)}`;",
            // The constructor/call reference itself can be a fresh computed
            // base evaluated before a collecting key expression.
            r"result=new (({C:function(){this.answer=42;}})[(churn(),'C')])().answer;",
            r"result=({answer:42,m(){return this.answer;}})[(churn(),'m')]();",
            // A returned proxy observes the class field descriptor via a
            // getter, while the initializer's fresh object is still temporary.
            r"var Parent=function(){return new Proxy({}, {
                get defineProperty(){churn();return Reflect.defineProperty;}
            });};
            var Child=class extends Parent{field={answer:42};};
            result=new Child().field.answer;",
        ] {
            assert_eq!(
                run_collecting_expression(source),
                JsValue::Number(42.0),
                "{source}"
            );
        }
    }

    #[test]
    fn abrupt_constructor_and_array_like_argument_evaluation_releases_roots() {
        for source in [
            r"try {new (function(){})({x:40}, (churn(), (()=>{throw 42;})()));}
            catch(e){result=e;}",
            r"try {Reflect.construct(function(){}, {
                length:2, get 0(){return {x:40};}, get 1(){churn();throw 42;}
            });} catch(e){result=e;}",
            r"var Parent=class{}; var Child=class extends Parent {
                constructor(){super({x:40}, (churn(), (()=>{throw 42;})()));}
            }; try {new Child();} catch(e){result=e;}",
        ] {
            assert_eq!(
                run_collecting_expression(source),
                JsValue::Number(42.0),
                "{source}"
            );
        }
    }

    #[test]
    fn array_results_survive_getters_callbacks_and_species_constructors() {
        for (expression, expected) in [
            ("src().slice()", "3,4"),
            ("src().splice(0, 2)", "3,4"),
            ("src().map(x => x + 1)", "4,5"),
            ("[3,4].filter(x => { churn(); return x === 3; })", "3"),
            ("[src()].flat()", "3,4"),
            ("[0].flatMap(() => src())", "3,4"),
            ("[4,3].toSorted((a,b) => { churn(); return a-b; })", "3,4"),
            ("src().toReversed()", "4,3"),
            ("src().toSpliced(1, 0, 5)", "3,5,4"),
            ("src().with(1, 5)", "3,5"),
            ("[0].concat(src())", "0,3,4"),
            ("Array.from(src())", "3,4"),
            ("Array.from(iterable())", "42"),
            ("[[1], src()].flatMap(x => x)", "1,3,4"),
            (
                "[[4,3].toSorted((a,b) => { churn(); return a-b; })[0]]",
                "3",
            ),
            (
                "[[1,2].reduce((a,x) => { churn(); return {sum:a.sum+x}; }, {sum:0}).sum]",
                "3",
            ),
            (
                "[Array.prototype.reduce.call({0: 3, get 1() { churn(); return 4; }, length: 2}, (a,x) => ({sum: a.sum + x}), {sum:0}).sum]",
                "7",
            ),
            (
                "Array.from({length:2, 0:3, 1:4}, x => { churn(); return x+1; })",
                "4,5",
            ),
            (
                "(() => { let a = src(); a.constructor = { [Symbol.species]: function () { return []; } }; return a.slice(); })()",
                "3,4",
            ),
        ] {
            assert_eq!(
                run_collecting_expression(&format!("result = ({expression}).join(',');")),
                JsValue::String(expected.into()),
                "{expression}"
            );
        }
    }

    #[test]
    fn promise_results_survive_executors_thenable_accessors_and_callbacks() {
        for (expression, expected) in [
            ("new Promise(resolve => { churn(); resolve(3); })", "3"),
            (
                "new Promise(() => { churn(); throw new Error('failed'); })",
                "failed",
            ),
            (
                "Promise.resolve({get then() { churn(); return resolve => resolve(7); }})",
                "7",
            ),
            ("Promise.try(() => { churn(); return 4; })", "4"),
            ("Promise.all(iterable())", "[42]"),
            (
                "Promise.all([{get then() { churn(); return resolve => resolve(7); }}])",
                "[7]",
            ),
            (
                "Promise.resolve(5).then(x => { churn(); return x + 1; })",
                "6",
            ),
            ("Promise.resolve(8).finally(() => { churn(); })", "8"),
        ] {
            assert_eq!(
                run_collecting_expression(&format!(
                    "({expression}).then(x => result = JSON.stringify(x), e => result = e.message);"
                )),
                JsValue::String(expected.into()),
                "{expression}"
            );
        }
    }

    #[test]
    fn rust_local_array_payload_is_rooted_during_capacity_collection() {
        let dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let child = runtime.realm.create_ordinary_object();
        assert!(
            runtime
                .realm
                .set_property_str(child, "n", JsValue::Number(42.0))
        );
        let owner = runtime.realm.create_ordinary_object();
        assert!(
            runtime
                .realm
                .set_property_str(owner, "child", JsValue::Object(child))
        );
        let garbage = runtime.realm.create_ordinary_object();
        runtime.gc_threshold_objects = runtime.realm.object_count();
        let baseline_roots = runtime.transient_roots.len();
        let array = runtime
            .create_array_from_values(&[JsValue::Object(owner), JsValue::Null])
            .unwrap();
        assert_eq!(
            runtime.realm.get_property(array, "0"),
            Some(JsValue::Object(owner))
        );
        assert_eq!(
            runtime.realm.get_property(owner, "child"),
            Some(JsValue::Object(child))
        );
        assert_eq!(
            runtime.realm.get_property(child, "n"),
            Some(JsValue::Number(42.0))
        );
        assert!(runtime.realm.object(garbage).is_none());
        assert_eq!(runtime.transient_roots.len(), baseline_roots);
    }

    #[test]
    fn intl_array_parts_retain_each_object_across_in_turn_collections() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime.gc_threshold_objects = runtime.realm.object_count();
        let baseline_roots = runtime.transient_roots.len();
        let result = runtime.execute(&mut dom, r"
            const f = new Intl.NumberFormat('en-US', {style:'currency', currency:'USD'});
            const d = new Intl.DateTimeFormat('en-US', {timeZone:'UTC', year:'numeric', month:'numeric', day:'numeric'});
            const s = new Intl.Segmenter('en-US', {granularity:'word'}).segment('one two');
            var ok = true;
            for (let i=0; i<4000; i++) {
                const p=f.formatToParts(12.34), date=d.formatToParts(0), words=s.toArray();
                if(p.length!==4 || p[0].type!=='currency' || p[0].value!=='$' ||
                    p[1].value!=='12' || p[2].value!=='.' || p[3].value!=='34' ||
                    date.find(x=>x.type==='year').value!=='1970' ||
                    words.length!==3 || words[0].segment!=='one' || words[2].index!==4) {
                    ok=false; break;
                }
            }
            ok
        ").expect("formatted payload objects must survive real, enabled GC");
        assert_eq!(result.value, JsValue::Boolean(true));
        assert_eq!(runtime.transient_roots.len(), baseline_roots);
    }

    #[test]
    fn transient_collection_iterations_and_rest_pairs_survive_in_turn_gc() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r"
            var map = new Map();
            for (var i = 0; i < 4096; i++) map.set(i, { value: i });
        ",
            )
            .unwrap();
        runtime.gc_threshold_objects = runtime.realm.object_count() + 1;
        let baseline_roots = runtime.transient_roots.len();
        assert_eq!(
            runtime
                .execute(
                    &mut dom,
                    r"
                var sum = 0, count = 0;
                for (var pair of map.entries()) { sum += pair[1].value; count++; }
                count + sum
            "
                )
                .expect("temporary for-of iterator must remain rooted during GC")
                .value,
            JsValue::Number(8_390_656.0)
        );
        assert_eq!(runtime.transient_roots.len(), baseline_roots);
        runtime.gc_threshold_objects = runtime.realm.object_count() + 1;
        assert_eq!(
            runtime
                .execute(
                    &mut dom,
                    r"
                var [first, ...remaining] = map.entries();
                first[1].value + remaining[0][1].value +
                    remaining[4094][1].value + remaining.length
            "
                )
                .expect("each lazily yielded rest pair must remain rooted")
                .value,
            JsValue::Number(8_191.0)
        );
        assert_eq!(runtime.transient_roots.len(), baseline_roots);
    }

    #[test]
    fn live_map_entry_iterators_are_lazy_and_trace_the_target_until_exhaustion() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r"
            var map = new Map();
            for (var i = 0; i < 4096; i++) map.set(i, { value: i });
        ",
            )
            .unwrap();
        runtime.collect_garbage();
        let Some(JsValue::Object(target)) = runtime.realm.global("map") else {
            panic!("expected map object");
        };
        let before = runtime.realm.object_count();
        runtime
            .execute(&mut dom, "var iter = map.entries();")
            .unwrap();
        runtime.collect_garbage();
        // A fresh entries() iterator must not allocate thousands of pair arrays.
        assert!(runtime.realm.object_count() <= before + 4);
        let Some(JsValue::Object(iterator)) = runtime.realm.global("iter") else {
            panic!("expected iterator object");
        };
        assert!(matches!(runtime.realm.host_ref(iterator),
            Some(crate::value::ObjectHost::CollectionIterator {
                source: crate::value::IteratorSource::LiveCollection { target: Some(id), .. }, ..
            }) if *id == target
        ));
        assert!(runtime.realm.set_global("map", JsValue::Null));
        runtime.collect_garbage();
        assert!(runtime.realm.object(target).is_some());
        // Collect on the next allocation; the entry pair and the value both
        // need to survive allocating the direct IteratorResult wrapper.
        runtime.gc_threshold_objects = runtime.realm.object_count() + 1;
        assert_eq!(
            runtime
                .execute(&mut dom, "iter.next().value[1].value")
                .unwrap()
                .value,
            JsValue::Number(0.0)
        );
        assert_eq!(
            runtime
                .execute(
                    &mut dom,
                    r"
                var count = 0, last = -1;
                for (var pair of iter) { count++; last = pair[1].value; }
                count + last
            "
                )
                .unwrap()
                .value,
            JsValue::Number(8190.0)
        );
        assert!(runtime.realm.set_global("pair", JsValue::Null));
        runtime.collect_garbage();
        assert!(runtime.realm.object(target).is_none());
        assert!(matches!(
            runtime.realm.host_ref(iterator),
            Some(crate::value::ObjectHost::CollectionIterator {
                source: crate::value::IteratorSource::LiveCollection { target: None, .. },
                ..
            })
        ));
    }

    #[test]
    fn class_constructor_and_prototype_survive_gc_during_method_definition() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        // Initialize the prelude before arranging the threshold; otherwise
        // prelude allocation can collect before class construction starts.
        runtime.execute(&mut dom, "0").unwrap();
        let garbage = runtime.realm.create_object(None);
        runtime.gc_threshold_objects = runtime.realm.object_count() + 2;
        let rooted = runtime.transient_roots.len();
        let value = runtime
            .execute(
                &mut dom,
                r"
            class C {
                method() { return 17; }
                static n() { return 23; }
                get value() { return 4; }
                static field = { x: 5 };
            }
            new C().method() + C.n() + new C().value + C.field.x
        ",
            )
            .expect("class under in-turn GC pressure")
            .value;
        assert_eq!(value, JsValue::Number(49.0));
        assert!(
            runtime.realm.object(garbage).is_none(),
            "collection actually occurred"
        );
        assert_eq!(runtime.transient_roots.len(), rooted);
    }

    #[test]
    fn temporary_class_heritage_and_computed_keys_survive_gc_and_abrupt_exit() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r"
            function churn() { for (var i=0;i<4000;i++) { var unused={i:i}; } }
        ",
            )
            .unwrap();
        let garbage = runtime.realm.create_object(None);
        runtime.gc_threshold_objects = runtime.realm.object_count() + 24;
        let roots = runtime.transient_roots.len();
        let value = runtime
            .execute(
                &mut dom,
                r"
            var D = class extends (class { base() { return 11; } }) {
                [{ toString() { churn(); return 'derived'; } }]() { return this.base()+7; }
                static field = { answer: 3 };
            };
            new D().derived() + D.field.answer
        ",
            )
            .expect("temporary heritage and key stay alive")
            .value;
        assert_eq!(value, JsValue::Number(21.0));
        assert!(runtime.realm.object(garbage).is_none());
        assert_eq!(runtime.transient_roots.len(), roots);
        let value = runtime
            .execute(
                &mut dom,
                r"
            var caught=0;
            try { var bad = class extends (class {}) {
                [(() => { throw 9; })()]() {}
            }; } catch(e) { caught=e; }
            try { var bad2 = class { static x = (() => { throw 8; })(); }; }
            catch(e) { caught+=e; }
            caught
        ",
            )
            .unwrap()
            .value;
        assert_eq!(value, JsValue::Number(17.0));
        assert_eq!(
            runtime.transient_roots.len(),
            roots,
            "abrupt class evaluation must release temporary roots"
        );
    }

    #[test]
    fn nested_generator_preserves_outer_lexical_values_during_collection() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r"
            function churn() { for (let i=0; i<4000; i++) { let unused={i}; } }
            function* inner() { churn(); yield {answer: 41}; }
            function* outer() {
                let head = [1, 2];
                for (const value of inner()) yield head.concat([value.answer]);
            }
        ",
            )
            .unwrap();
        let garbage = runtime.realm.create_object(None);
        runtime.gc_threshold_objects = runtime.realm.object_count() + 24;
        let roots = runtime.transient_roots.len();
        let scopes = runtime.suspended_environments.len();
        let value = runtime
            .execute(&mut dom, "outer().next().value.join(',')")
            .unwrap()
            .value;
        assert_eq!(value, JsValue::String("1,2,41".into()));
        assert!(
            runtime.realm.object(garbage).is_none(),
            "inner generator must have caused GC"
        );
        assert_eq!(runtime.transient_roots.len(), roots);
        assert_eq!(runtime.suspended_environments.len(), scopes);
    }

    #[test]
    fn zip_keeps_new_iterator_records_and_yielded_objects_during_collection() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r"
            function churn() { for (let i=0; i<4000; i++) { let unused={i}; } }
            let first = { [Symbol.iterator]() { return {
                next() { return {done: false, value: {answer: 41}}; }
            }; } };
            let second = { [Symbol.iterator]() {
                churn();
                return { next() { churn(); return {done: false, value: {answer: 1}}; } };
            } };
        ",
            )
            .unwrap();
        let garbage = runtime.realm.create_object(None);
        runtime.gc_threshold_objects = runtime.realm.object_count() + 24;
        let roots = runtime.transient_roots.len();
        let value = runtime
            .execute(
                &mut dom,
                r"
            let row = Iterator.zip([first, second]).next().value;
            row[0].answer + row[1].answer
        ",
            )
            .unwrap()
            .value;
        assert_eq!(value, JsValue::Number(42.0));
        assert!(
            runtime.realm.object(garbage).is_none(),
            "zip callbacks must have caused GC"
        );
        assert_eq!(runtime.transient_roots.len(), roots);
    }

    #[test]
    fn iterator_result_allocation_pins_fresh_object_value() {
        let dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let value = runtime.realm.create_ordinary_object();
        let garbage = runtime.realm.create_ordinary_object();
        runtime.gc_threshold_objects = runtime.realm.object_count();
        let roots = runtime.transient_roots.len();
        let result = runtime
            .iterator_result(JsValue::Object(value), false)
            .unwrap();
        assert!(matches!(result, JsValue::Object(_)));
        assert!(runtime.realm.object(value).is_some());
        assert!(runtime.realm.object(garbage).is_none());
        assert_eq!(runtime.transient_roots.len(), roots);
    }

    #[test]
    fn weak_map_values_follow_live_keys_across_maps_and_drop_cycles() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime.execute(&mut dom, r"
            var root = {}, a = new WeakMap(), b = new WeakMap(), c = new WeakMap(), weak = new WeakSet();
            var strong = new Map(), kept = [];
            (function () {
                for (var i = 0; i < 128; i++) {
                    var key = {};
                    a.set(key, { back: key, index: i });
                    weak.add(key);
                    if (i % 8 === 0) kept.push(key);
                    if (i === 17) strong.set(key, 17);
                }
                var k = {}, k2 = {};
                b.set(root, k);
                a.set(k, k2);
                c.set(k2, { answer: 42 });
                c.set(root, { answer: 84 });
                var dead1 = {}, dead2 = {};
                b.set(dead1, dead2);
                c.set(dead2, dead1);
            })();
        ").unwrap();
        let size = |runtime: &JsRuntime, name| {
            let Some(JsValue::Object(id)) = runtime.realm.global(name) else {
                panic!("missing {name}")
            };
            let Some(crate::value::ObjectHost::Collection { entries, .. }) =
                runtime.realm.host_ref(id)
            else {
                panic!("missing collection")
            };
            entries.len()
        };
        assert_eq!(size(&runtime, "a"), 129);
        runtime.collect_garbage();
        assert_eq!(size(&runtime, "a"), 18);
        assert_eq!(size(&runtime, "b"), 1);
        assert_eq!(size(&runtime, "c"), 2);
        assert_eq!(size(&runtime, "weak"), 17);
        assert_eq!(
            runtime
                .execute(
                    &mut dom,
                    r"
            c.get(a.get(b.get(root))).answer + c.get(root).answer +
            a.get(kept[15]).index + Number(weak.has(kept[15]))
        "
                )
                .unwrap()
                .value,
            JsValue::Number(247.0)
        );
        runtime
            .execute(&mut dom, "root = null; kept = null; strong.clear();")
            .unwrap();
        runtime.collect_garbage();
        for collection in ["a", "b", "c", "weak"] {
            assert_eq!(size(&runtime, collection), 0);
        }
    }

    #[test]
    fn marking_nested_host_references_does_not_recurse_on_the_native_stack() {
        let dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let mut last = runtime.realm.create_ordinary_object();
        let first = last;
        for _ in 0..30_000 {
            last = runtime
                .realm
                .create_wrapped_function(runtime.realm.current_realm(), last);
        }
        runtime.transient_roots.push(last);
        runtime.collect_garbage();
        assert!(runtime.realm.object(first).is_some());
        runtime.transient_roots.clear();
        assert!(runtime.collect_garbage() >= 30_001);
    }

    #[test]
    fn regex_records_follow_wrapper_lifetimes_and_reuse_slots() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                "var kept = /keep/g; kept.lastIndex = 2; var iterator = 'ab ab'.matchAll(/ab/g);",
            )
            .unwrap();
        runtime.collect_garbage();
        let capacity = runtime.regexes.entries.len();
        for batch in 0..8 {
            // Create enough unique patterns to invalidate the bounded compile
            // cache. The first discarded pattern must no longer have any owner
            // after the wrapper is swept. Retained RegExp and matchAll matcher
            // instances must be unaffected by reusing the released indices.
            let mut first = None;
            for i in 0..512 {
                let pattern = crate::utf16::JsString::from(format!("discard-{batch}-{i}"));
                let object = runtime.construct_regex(&pattern, "").unwrap();
                if i == 0 {
                    let index = runtime.realm.regexp_index_of(object).unwrap();
                    let weak = std::rc::Rc::downgrade(&runtime.regexes[index].compiled);
                    first = Some((object, index, weak));
                }
            }
            let (object, index, weak) = first.unwrap();
            assert!(weak.upgrade().is_some());
            runtime.collect_garbage();
            assert!(runtime.realm.object(object).is_none());
            assert!(runtime.regexes.get(index).is_none());
            assert!(weak.upgrade().is_none(), "discarded pattern still retained");
            assert!(runtime.regexes.entries.len() <= capacity + 512);
        }
        let result = runtime
            .execute(
                &mut dom,
                "[kept.source, kept.flags, kept.lastIndex, iterator.next().value[0], \
                 iterator.next().value.index, iterator.next().done].join(',')",
            )
            .unwrap();
        assert_eq!(result.value, JsValue::String("keep,g,2,ab,3,true".into()));
    }

    #[test]
    fn regexp_allocation_collects_during_a_turn_and_enforces_the_heap_limit() {
        let mut dom = parse_document("<body>").dom;
        let limits = crate::RuntimeLimits {
            max_heap_objects: 4096,
            ..crate::RuntimeLimits::default()
        };
        let mut runtime = JsRuntime::with_limits(&dom, limits);
        let result = runtime
            .execute(
                &mut dom,
                r"
                    var kept = /keep/g;
                    var total = 0;
                    for (var i = 0; i < 6000; i++) {
                        var regex = new RegExp('^row-' + i + '$');
                        if (regex.test('row-' + i)) total += i + 1;
                    }
                    kept.lastIndex = 2;
                    [total, kept.source, kept.lastIndex].join(',');
                ",
            )
            .unwrap();
        assert_eq!(result.value, JsValue::String("18003000,keep,2".into()));
        assert!(runtime.realm.object_count() <= limits.max_heap_objects);
        assert!(runtime.regexes.entries.len() < 6000);
        let error = runtime
            .execute(
                &mut dom,
                "var live = []; for (var i = 0; i < 6000; i++) live[i] = /keep/;",
            )
            .expect_err("live RegExp wrappers must not bypass the object heap limit");
        assert_eq!(error.kind(), crate::JsErrorKind::ResourceLimit);
        assert!(runtime.realm.object_count() <= limits.max_heap_objects);
    }

    #[test]
    fn regexp_callbacks_keep_live_records_and_temporary_prototypes() {
        let mut dom = parse_document("<body>").dom;
        let limits = crate::RuntimeLimits {
            max_heap_objects: 4096,
            ..crate::RuntimeLimits::default()
        };
        let mut runtime = JsRuntime::with_limits(&dom, limits);
        let result = runtime
            .execute(
                &mut dom,
                r"
                    function churn() {
                        for (var j = 0; j < 6000; j++) {
                            var discarded = new RegExp('temp-' + j);
                        }
                    }
                    var rx = /wrong/;
                    rx.lastIndex = { valueOf() { churn(); rx.compile('ab', 'g'); return 0; } };
                    var match = rx.exec('ab');
                    var after = rx.lastIndex;
                    var NewTarget = new Proxy(function() {}, {
                        get(target, property) {
                            if (property === 'prototype') return { tag: 'fresh' };
                            return target[property];
                        }
                    });
                    var made = Reflect.construct(RegExp, [{ toString() { churn(); return 'z'; } }, 'g'], NewTarget);
                    var multi = /ab/g;
                    multi.lastIndex = { valueOf() { churn(); return 0; } };
                    var iterator = 'ab ab'.matchAll(multi);
                    var split = 'a,b'.split(/,/, { valueOf() { churn(); return 9; } });
                    [match[0], after, Object.getPrototypeOf(made).tag,
                     iterator.next().value[0], iterator.next().value.index, split.join('|')].join(',');
                ",
            )
            .unwrap();
        assert_eq!(result.value, JsValue::String("ab,2,fresh,ab,3,a|b".into()));
    }

    #[test]
    fn structured_clone_keeps_partial_regexp_graph_across_collection() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                "var input = []; for (var i = 0; i < 100; i++) \
                 input.push(new RegExp('source-' + i, 'g')); input[0].lastIndex = 3;",
            )
            .unwrap();
        // The first clone array allocation fits, the following RegExp
        // allocation collects. Its partially built result is held only by Rust.
        runtime.gc_threshold_objects = runtime.realm.object_count() + 1;
        let result = runtime
            .execute(
                &mut dom,
                r"
                    var cloned = structuredClone(input);
                    var count = 0;
                    for (var j = 0; j < 100; j++) {
                        if (cloned[j].source === 'source-' + j && cloned[j].flags === 'g' &&
                            cloned[j].lastIndex === 0) count++;
                    }
                    [count, input[0].lastIndex, cloned.length].join(',');
                ",
            )
            .unwrap();
        assert_eq!(result.value, JsValue::String("100,3,100".into()));
    }

    #[test]
    fn threshold_tracks_live_objects_instead_of_cumulative_allocation() {
        let dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime.collect_garbage_and_update_threshold();
        let initial = runtime.gc_threshold_objects;
        for _ in 0..8 {
            for _ in 0..64 {
                runtime.realm.create_object(None);
            }
            runtime.collect_garbage_and_update_threshold();
            assert_eq!(runtime.gc_threshold_objects, initial);
        }
    }
    #[test]
    fn suspended_object_rest_keeps_original_source_and_result_live_during_collection() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        install_force_pattern_collection(&mut runtime);
        runtime
            .execute(
                &mut dom,
                r"
            var target={};
            function* g(){
                ({[yield 'property']:target.x,...target[yield 'rest']}={
                    a:1,
                    get b(){forceGC();return {tag:2}},
                    get c(){forceGC();return 3}
                });
            }
            var it=g(), first=it.next(), second=it.next('a');
        ",
            )
            .unwrap();
        runtime.collect_garbage();
        let value=runtime.execute(&mut dom,
            "it.next('rest');[first.value,second.value,target.x,target.rest.b.tag,target.rest.c].join(',')")
            .unwrap().value;
        assert_eq!(value, JsValue::String("property,rest,1,2,3".into()));
        assert_eq!(runtime.transient_roots, []);
    }
    #[test]
    fn synchronous_destructuring_keeps_target_key_source_and_original_throw_rooted() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        install_force_pattern_collection(&mut runtime);
        let result=runtime.execute(&mut dom,r"
            var written,tag,result;
            function base(){return {set a(v){written=v.tag}}}
            function key(){forceGC();return {toString(){forceGC();return 'a'}}}
            function source(){return {tag:17,[Symbol.iterator](){return {
                next(){forceGC(); return {done:false,value:{tag:42}}},
                return(){forceGC();return {}}
            }}}}
            result=([base()[key()]]=source());
            var bad={[Symbol.iterator](){return {next(){return {done:false,value:0}},return(){forceGC();throw {replacement:1}}}}};
            try{[(()=>{throw {tag:77}})().x]=bad}catch(e){tag=e.tag}
            [written,result.tag,tag].join(',')
        ").unwrap().value;
        assert_eq!(result, JsValue::String("42,17,77".into()));
        assert_eq!(runtime.transient_roots, []);
    }
}
