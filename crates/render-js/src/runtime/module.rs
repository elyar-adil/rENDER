//! Module records, linking, evaluation, and dynamic import (ECMA-262 §16.2.1
//! and §13.3.10), with the import-defer and source-phase extensions.
//!
//! A module owns one environment. Import bindings are not copies: the
//! importing environment holds an [`ImportRef`] and every read resolves it to
//! the exporter's binding cell, which is what makes bindings live and lets
//! cyclic graphs work for hoisted declarations.
//!
//! Module sources come from the host's [`ModuleLoader`]. [`JsRuntime::load_module`]
//! fetches a module's static graph through it, [`JsRuntime::link_module`] and
//! [`JsRuntime::evaluate_module`] link and evaluate a declared module, and
//! `import()` drives the same steps from script code. Evaluation follows the
//! cyclic-module algorithms of §16.2.1.5: a module whose body has a top-level
//! `await`, or that depends on one, completes asynchronously, its body running
//! as a coroutine.
//!
//! A deferred import (`import defer * as ns`) requests its module without
//! evaluating it. The deferred namespace object evaluates the module the first
//! time a string-keyed property of it is used, synchronously, unless that is not
//! possible (the import-defer proposal's `EnsureDeferredNamespaceEvaluation`).
//!
//! Deviations, deliberate and recorded: import attributes reach the loader only
//! for dynamic imports, since static requests do not record theirs; a source-phase
//! import always fails, as a source-text module has no source object.

use super::build_line_starts;
use super::builtins::promise::PromiseState;
use super::coroutine::{Compiler, statements_have_suspend};
use super::types::{Binding, BindingRead, Environment, EnvironmentRecord, PromiseCapability};
use crate::module::{IMPORT_META_BINDING, ImportName, ImportPhase, ModuleInfo};
use crate::parser::{Statement, VariableKind};
use crate::value::{NamespaceExport, ObjectHost};
use crate::{CompiledScript, JsError, JsRuntime, JsValue, ObjectId, RealmId, ScriptOutcome};
use render_dom::Dom;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Debug;
use std::rc::Rc;
use std::sync::Arc;

/// The host's source of modules (ECMA-262 16.2.1.10 `HostLoadImportedModule`).
///
/// The engine calls it for every specifier that a dynamic `import()` names and
/// for every static request of a module it declares. The loader resolves the
/// specifier against `referrer` (the base URL of the module or script that
/// asks), reads and parses the module, and returns its key with the compiled
/// source. An unresolvable or unreadable module, or source that does not parse
/// as a module, is an error.
pub trait ModuleLoader: Debug {
    /// Load the module `specifier` names from `referrer`, with its import
    /// `attributes` as `(key, value)` pairs.
    ///
    /// # Errors
    ///
    /// Returns the error the import rejects with.
    fn load(
        &mut self,
        referrer: &str,
        specifier: &str,
        attributes: &[(String, String)],
    ) -> Result<(String, CompiledScript), JsError>;
}

/// One dynamic `import()` the host must resolve asynchronously.
///
/// The runtime queues this when no synchronous [`ModuleLoader`] is installed.
/// The embedding drains it through [`JsRuntime::take_pending_module_loads`],
/// fetches the specifier (using the document's import map), then calls
/// [`JsRuntime::resolve_dynamic_import`] or
/// [`JsRuntime::reject_dynamic_import`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingModuleLoad {
    /// Correlation id echoed back to the resolve/reject methods.
    pub id: u64,
    /// Base URL of the module or script that called `import()`.
    pub referrer: String,
    /// Specifier exactly as the script wrote it.
    pub specifier: String,
    /// Import attributes as `(key, value)` pairs.
    pub attributes: Vec<(String, String)>,
    /// A nested browsing context requires its own same-origin fetch policy.
    /// The embedding must not use the parent document's import map or follow
    /// a cross-origin dependency/redirect for this request.
    pub nested_origin: Option<String>,
    /// An inline parser-initiated module has source rather than a root fetch.
    pub inline_module: Option<InlineModuleSource>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineModuleSource {
    pub key: String,
    pub source: String,
}

/// One compiled module and its specifier resolutions, handed to the runtime
/// when an asynchronous dynamic import finishes fetching.
#[derive(Clone, Debug, PartialEq)]
pub struct DynamicModuleUnit {
    pub key: String,
    pub compiled: CompiledScript,
    pub resolutions: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub(super) struct PendingModuleImportState {
    promise: usize,
    object: ObjectId,
    phase: ImportPhase,
    realm: RealmId,
    nested_owner: Option<RealmId>,
    shared_key: Option<ChildModuleKey>,
}

/// Child documents have no connected import map yet. Only reuse exact URL
/// resolutions within the same current child realm; never treat the network
/// HTTP cache as the module map or share an evaluated record across realms.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ChildModuleKey {
    pub(super) realm: usize,
    url: String,
}

#[derive(Clone, Debug)]
pub(super) enum ChildModuleLoad {
    Loading { leader: u64, followers: Vec<u64> },
    Loaded(String),
    ParseError(JsValue),
}

// Bound this first module-map fast path independently of HTTP cache capacity.
// Existing keys remain usable. On exhaustion new keys take the ordinary graph
// route, with no change to the embedding's same-origin/redirect policy.
const MAX_CHILD_MODULE_KEYS: usize = 4096;
const MAX_CHILD_MODULE_URL_BYTES: usize = 8192;

/// The status of a cyclic module record (ECMA-262 16.2.1.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Unlinked,
    Linking,
    Linked,
    Evaluating,
    EvaluatingAsync,
    Evaluated,
}

/// Where an imported name lives: an export of another declared module.
#[derive(Clone, Debug)]
pub(super) struct ImportRef {
    pub(super) module: String,
    pub(super) name: String,
}

#[derive(Debug)]
pub(super) struct ModuleRecord {
    pub(super) environment: Environment,
    info: Arc<ModuleInfo>,
    statements: Arc<Vec<Statement>>,
    source: Arc<str>,
    /// Module specifier as written -> key of the module it resolves to.
    resolutions: BTreeMap<String, String>,
    status: Status,
    /// [[`EvaluationError`]]: the error the evaluation of this module completed with.
    pub(super) evaluation_error: Option<JsError>,
    dfs_index: usize,
    dfs_ancestor_index: usize,
    /// [[`CycleRoot`]]: the module whose evaluation completes this module's strongly connected component.
    cycle_root: Option<String>,
    /// [[`HasTLA`]]: the body has a top-level `await` or `for await`.
    has_tla: bool,
    /// [[`AsyncEvaluation`]], with [[`AsyncEvaluationOrder`]] fixing the order of completion.
    async_evaluation: bool,
    async_order: u64,
    pending_async_dependencies: usize,
    async_parent_modules: Vec<String>,
    /// [[`TopLevelCapability`]]: the promise `Evaluate` returned to its caller.
    pub(super) top_level_capability: Option<usize>,
    /// [[Namespace]]: the namespace object, once it has been created.
    pub(super) namespace: Option<ObjectId>,
    /// The namespace object an `import defer` sees, created apart from [[Namespace]].
    pub(super) deferred_namespace: Option<ObjectId>,
}

/// Where an exported name resolves (ECMA-262 16.2.1.6.2 `ResolveExport`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Resolution {
    /// A binding `local` of `module`'s environment.
    Binding {
        module: String,
        local: String,
    },
    /// The namespace object of `module` (`export * as name`).
    Namespace(String),
    Null,
    Ambiguous,
}

impl JsRuntime {
    /// Install the host's module loader, which dynamic `import()` and
    /// [`Self::load_module`] fetch modules through.
    pub fn set_module_loader(&mut self, loader: Box<dyn ModuleLoader>) {
        self.module_loader = Some(loader);
    }

    /// The module records of the current realm. A module belongs to the realm
    /// that declared it (ECMA-262 16.2.1.6): its environment, namespace and
    /// evaluation state live in that realm's map.
    fn modules(&self) -> &BTreeMap<String, ModuleRecord> {
        &self.modules[self.realm.current_realm().0]
    }

    fn modules_mut(&mut self) -> &mut BTreeMap<String, ModuleRecord> {
        let realm = self.realm.current_realm().0;
        &mut self.modules[realm]
    }

    /// Instantiate a module: create its environment, hoist its declarations,
    /// and wire its import bindings to the modules named in `resolutions`.
    ///
    /// # Errors
    ///
    /// Fails if `script` was not compiled as a module, a requested specifier
    /// has no resolution, or declaration instantiation fails.
    pub fn declare_module(
        &mut self,
        key: &str,
        script: &CompiledScript,
        resolutions: BTreeMap<String, String>,
    ) -> Result<(), JsError> {
        let Some(info) = script.module.clone() else {
            return Err(JsError::type_error("declare_module needs a module script"));
        };
        for request in &info.requests {
            if !resolutions.contains_key(request) {
                return Err(JsError::reference(format!(
                    "module specifier {request:?} was not resolved"
                )));
            }
        }
        let mut record = EnvironmentRecord {
            function_scope: true,
            module: Some(key.to_owned()),
            ..EnvironmentRecord::default()
        };
        let initialized = |value| Binding {
            value,
            mutable: false,
            initialized: true,
            kind: VariableKind::Const,
        };
        record
            .bindings
            .insert(Rc::from("this"), initialized(JsValue::Undefined));
        let meta = self.realm.create_ordinary_object();
        self.realm.set_property(
            meta,
            "url".to_owned(),
            JsValue::String(script.source_name().unwrap_or(key).into()),
        );
        record.bindings.insert(
            Rc::from(IMPORT_META_BINDING),
            initialized(JsValue::Object(meta)),
        );
        for entry in &info.imports {
            let target = resolutions[&entry.request].clone();
            match &entry.imported {
                ImportName::Named(name) => {
                    record.imports.insert(
                        entry.local.clone(),
                        ImportRef {
                            module: target,
                            name: name.clone(),
                        },
                    );
                }
                ImportName::Namespace => {
                    // Bound when the module links, once its exports are known.
                    record.bindings.insert(
                        Rc::from(entry.local.as_str()),
                        Binding {
                            value: JsValue::Undefined,
                            mutable: false,
                            initialized: false,
                            kind: VariableKind::Const,
                        },
                    );
                }
            }
        }
        let environment: Environment = Rc::new(RefCell::new(record));
        let has_tla = statements_have_suspend(&script.statements);
        self.modules_mut().insert(
            key.to_owned(),
            ModuleRecord {
                environment: environment.clone(),
                info,
                statements: Arc::clone(&script.statements),
                source: Arc::clone(&script.source),
                resolutions,
                status: Status::Unlinked,
                evaluation_error: None,
                dfs_index: 0,
                dfs_ancestor_index: 0,
                cycle_root: None,
                has_tla,
                async_evaluation: false,
                async_order: 0,
                pending_async_dependencies: 0,
                async_parent_modules: Vec::new(),
                top_level_capability: None,
                namespace: None,
                deferred_namespace: None,
            },
        );
        let suspended = self.suspend_scopes();
        let saved = std::mem::replace(&mut self.environment, vec![environment]);
        let result = self.instantiate_statements(&script.statements);
        self.environment = saved;
        self.resume_scopes(suspended);
        result
    }

    /// Declare `script` as the module `key` together with every module its
    /// static graph requests, fetched through the installed loader
    /// (ECMA-262 16.2.1.5.2 `LoadRequestedModules`).
    ///
    /// # Errors
    ///
    /// Returns the first load, parse or declaration error of the graph. A graph
    /// that fails to load declares none of its modules.
    pub fn load_module(&mut self, key: &str, script: &CompiledScript) -> Result<(), JsError> {
        if self.modules().contains_key(key) {
            return Ok(());
        }
        self.with_module_loader(|runtime, loader| runtime.load_graph(loader, key, script.clone()))
    }

    /// Whether a module with this key has been declared.
    #[must_use]
    pub fn has_module(&self, key: &str) -> bool {
        self.modules().contains_key(key)
    }

    /// The error that completed the evaluation of module `key`, if it failed.
    /// An asynchronous evaluation can fail after [`Self::evaluate_module`]
    /// returns, so an embedder reads this once its job queue has drained.
    #[must_use]
    pub fn module_evaluation_error(&self, key: &str) -> Option<JsError> {
        self.modules().get(key)?.evaluation_error.clone()
    }

    /// Link the graph of module `key` (ECMA-262 16.2.1.5.1 Link): every import
    /// and indirect export must resolve. A failure leaves every module this call
    /// started linking unlinked, and no module body has run.
    ///
    /// # Errors
    ///
    /// Returns a `SyntaxError` for an export that is missing or ambiguous, or
    /// for a source-phase import, which a source-text module cannot provide.
    pub fn link_module(&mut self, key: &str) -> Result<(), JsError> {
        let mut stack = Vec::new();
        let result = self.inner_module_linking(key, &mut stack, 0);
        if result.is_err() {
            for module in stack {
                if let Some(record) = self.modules_mut().get_mut(&module) {
                    record.status = Status::Unlinked;
                }
            }
        }
        result.map(|_| ())
    }

    /// Link and evaluate a declared module, and everything it depends on. Each
    /// module body runs at most once; a failure is remembered and re-thrown to
    /// every later importer.
    ///
    /// # Errors
    ///
    /// Returns the link error, or the error the module's synchronous evaluation
    /// completed with. An asynchronous failure is reported by
    /// [`Self::module_evaluation_error`] once the job queue has drained.
    pub fn evaluate_module(&mut self, dom: &mut Dom, key: &str) -> Result<ScriptOutcome, JsError> {
        self.last_escaped_error = None;
        self.ensure_prelude(dom);
        let from_revision = dom.revision();
        self.transient_roots.clear();
        self.collect_garbage_if_due();
        self.steps_remaining = self.limits.max_execution_steps;
        self.calls_active = 0;
        self.dom_nodes_created = 0;
        // Document module entries are scheduled after parsing. Its body
        // content handler must already be active before a module replaces it.
        self.sync_body_load_content(dom, self.current_realm(), false)?;
        self.active_script_kinds.push(true);
        let suspended = self.suspend_scopes();
        let saved = std::mem::take(&mut self.environment);
        let result = self
            .link_module(key)
            .and_then(|()| self.module_evaluate(dom, key))
            .and_then(|_| match self.modules().get(key) {
                Some(record) if record.status == Status::Evaluated => {
                    record.evaluation_error.clone().map_or(Ok(()), Err)
                }
                _ => Ok(()),
            });
        self.active_script_kinds.pop();
        self.environment = saved;
        self.resume_scopes(suspended);
        if let Err(error) = &result {
            self.remember_escaped_error(error);
            self.report_uncaught_error(dom, error);
            self.remember_escaped_error(error);
        }
        result?;
        self.queue_mutation_deliveries(dom);
        Ok(ScriptOutcome {
            value: JsValue::Undefined,
            from_revision,
            to_revision: dom.revision(),
        })
    }

    /// Run `action` with the installed loader taken out of the runtime, so the
    /// loader and the runtime can be used together. The loader is put back after.
    fn with_module_loader<T>(
        &mut self,
        action: impl FnOnce(&mut Self, &mut Option<Box<dyn ModuleLoader>>) -> T,
    ) -> T {
        let mut loader = self.module_loader.take();
        let result = action(self, &mut loader);
        self.module_loader = loader;
        result
    }

    /// Declare `script` as module `key` and every module its requests reach.
    /// The modules are declared once the whole graph has been fetched, so a
    /// failure declares none of them.
    fn load_graph(
        &mut self,
        loader: &mut Option<Box<dyn ModuleLoader>>,
        key: &str,
        script: CompiledScript,
    ) -> Result<(), JsError> {
        let mut queue = VecDeque::from([(key.to_owned(), script)]);
        let mut queued = BTreeSet::from([key.to_owned()]);
        let mut fetched = Vec::new();
        while let Some((module_key, module_script)) = queue.pop_front() {
            let mut resolutions = BTreeMap::new();
            for request in module_script.module_requests() {
                let Some(loader) = loader.as_mut() else {
                    return Err(JsError::type_error(format!(
                        "module specifier {request:?} cannot be loaded: no module loader is installed"
                    )));
                };
                let (target, target_script) = loader.load(&module_key, request, &[])?;
                if !self.modules().contains_key(&target) && queued.insert(target.clone()) {
                    queue.push_back((target.clone(), target_script));
                }
                resolutions.insert(request.clone(), target);
            }
            fetched.push((module_key, module_script, resolutions));
        }
        for (module_key, module_script, resolutions) in fetched {
            self.declare_module(&module_key, &module_script, resolutions)?;
        }
        Ok(())
    }

    /// The referrer of a dynamic `import()` in the running code (ECMA-262
    /// `GetActiveScriptOrModule`). Module code, and functions created in it, carry
    /// their module's environment in their scope chain, so the innermost one
    /// names the module. Code outside any module refers to the document's base URL.
    pub(in crate::runtime) fn active_script_or_module(&self) -> String {
        self.environment
            .iter()
            .rev()
            .find_map(|environment| environment.borrow().module.clone())
            .unwrap_or_else(|| {
                let context = &self.contexts[self.current_realm().0];
                if context.frame.is_some() || context.module_scope_owner.is_some() {
                    self.script_filename
                        .clone()
                        .unwrap_or_else(|| context.base.to_string())
                } else {
                    self.realm.document_base_url()
                }
            })
    }

    /// `import(specifier, options)` (ECMA-262 13.3.10.1), and its deferred and
    /// source-phase forms. The returned promise settles once the module is loaded:
    /// with its namespace after evaluation, with the deferred namespace at once,
    /// or with a `SyntaxError` for a source-phase import. A failure before the
    /// module is loaded rejects it right away.
    pub(super) fn dynamic_import(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
        phase: ImportPhase,
    ) -> Result<JsValue, JsError> {
        let (promise, object) = self.create_promise_record()?;
        self.with_transient_roots(&[object], |runtime| {
            let referrer = runtime.active_script_or_module();
            let specifier = arguments.first().cloned().unwrap_or(JsValue::Undefined);
            let options = arguments.get(1).cloned();
            let request = runtime.import_request(dom, &specifier, options.as_ref());
            let nested_origin = runtime.nested_module_scope(dom);
            runtime.start_import(&referrer, request, nested_origin, promise, object, phase)?;
            Ok(JsValue::Object(object))
        })
    }

    /// Starts an import of the `request` (a specifier and its attributes) made
    /// from `referrer`, which settles `promise`, the promise object `object`.
    /// The module is fetched through the loader now; the rest of
    /// `ContinueDynamicImport` runs in a job, once the load settles. A request
    /// that cannot be fetched rejects `promise` right away.
    pub(in crate::runtime) fn start_import(
        &mut self,
        referrer: &str,
        request: Result<(String, Vec<(String, String)>), JsError>,
        nested_origin: Result<Option<(RealmId, String)>, JsError>,
        promise: usize,
        object: ObjectId,
        phase: ImportPhase,
    ) -> Result<(), JsError> {
        let ((specifier, attributes), nested_origin) = match (request, nested_origin) {
            (Ok(request), Ok(origin)) => (request, origin),
            (Err(error), _) | (_, Err(error)) => {
                let reason = self.error_value(&error);
                self.reject_promise(promise, &reason);
                return Ok(());
            }
        };
        // The optional synchronous host loader has no per-hop origin, MIME or
        // redirect checks. Child graphs must go through the browser policy.
        if nested_origin.is_some() && self.module_loader.is_some() {
            let error = JsError::type_error("nested imports require an origin-restricted loader");
            let reason = self.error_value(&error);
            self.reject_promise(promise, &reason);
            return Ok(());
        }
        if nested_origin.is_some() && !attributes.is_empty() {
            let error = JsError::type_error("nested import attributes are not supported");
            let reason = self.error_value(&error);
            self.reject_promise(promise, &reason);
            return Ok(());
        }
        // No synchronous loader: hand the request to the embedding, which
        // fetches through render-net (honouring the document's import map) and
        // calls resolve_dynamic_import when the graph is declared.
        if self.module_loader.is_none() {
            let id = self.next_module_load_id;
            self.next_module_load_id = self.next_module_load_id.saturating_add(1);
            let realm = self.current_realm();
            let (nested_owner, nested_origin) =
                nested_origin.map_or((None, None), |(owner, origin)| (Some(owner), Some(origin)));
            self.pending_module_loads.push(PendingModuleLoad {
                id,
                referrer: referrer.to_owned(),
                specifier,
                attributes,
                nested_origin,
                inline_module: None,
            });
            self.pending_module_imports.insert(
                id,
                PendingModuleImportState {
                    promise,
                    object,
                    phase,
                    realm,
                    nested_owner,
                    shared_key: None,
                },
            );
            self.pending_module_targets.insert(id, object);
            return Ok(());
        }
        let fetched = self.with_module_loader(|runtime, loader| {
            let Some(boxed) = loader.as_mut() else {
                return Err(JsError::type_error(
                    "import() cannot load a module: no module loader is installed",
                ));
            };
            let (key, script) = boxed.load(referrer, &specifier, &attributes)?;
            if !runtime.modules().contains_key(&key) {
                runtime.load_graph(loader, &key, script)?;
            }
            Ok(key)
        });
        match fetched {
            // A module that cannot be fetched rejects the import right away
            // (ContinueDynamicImport with an abrupt completion).
            Err(error) => {
                let reason = self.error_value(&error);
                self.reject_promise(promise, &reason);
            }
            // Otherwise the import continues in a job, when the load promise settles.
            Ok(key) => {
                let (load, _) = self.create_promise_record()?;
                self.resolve_promise(load, &JsValue::Undefined);
                let linked = self.native_callable(ObjectHost::DynamicImportLinked {
                    module: key,
                    promise,
                    object,
                    phase,
                });
                self.perform_then(load, Some(linked), None, None)?;
            }
        }
        Ok(())
    }

    /// The specifier string and import attributes of an `import()` call
    /// (ECMA-262 13.3.10.1 steps 3 to 10). Any failure is the import's rejection.
    fn import_request(
        &mut self,
        dom: &mut Dom,
        specifier: &JsValue,
        options: Option<&JsValue>,
    ) -> Result<(String, Vec<(String, String)>), JsError> {
        let specifier = self.to_string_value(dom, specifier)?.to_lossy();
        let mut attributes = Vec::new();
        let options = match options {
            None | Some(JsValue::Undefined) => return Ok((specifier, attributes)),
            Some(JsValue::Object(options)) => *options,
            Some(_) => {
                return Err(JsError::type_error(
                    "the second argument of import() must be an object",
                ));
            }
        };
        let with = match self.get_member(dom, options, "with")? {
            JsValue::Undefined => return Ok((specifier, attributes)),
            JsValue::Object(with) => with,
            _ => {
                return Err(JsError::type_error(
                    "the 'with' option of import() must be an object",
                ));
            }
        };
        for name in self.own_string_keys(dom, with)? {
            let key = crate::runtime::builtins::object::PropertyName::String(name.clone());
            let Some(descriptor) = self.own_descriptor(dom, with, &key)? else {
                continue;
            };
            if !descriptor.enumerable {
                continue;
            }
            match self.get_member(dom, with, &name)? {
                JsValue::String(value) => attributes.push((name, value.to_lossy())),
                _ => {
                    return Err(JsError::type_error(
                        "import attribute values must be strings",
                    ));
                }
            }
        }
        Ok((specifier, attributes))
    }

    /// Drain dynamic imports waiting for the embedding's asynchronous loader.
    #[must_use]
    pub fn take_pending_module_loads(&mut self) -> Vec<PendingModuleLoad> {
        std::mem::take(&mut self.pending_module_loads)
    }

    /// Whether any dynamic import is still waiting for the embedding.
    #[must_use]
    pub fn pending_module_load_queue_empty(&self) -> bool {
        self.pending_module_loads.is_empty()
            && self.pending_module_imports.is_empty()
            && self.pending_frame_modules.is_empty()
    }

    /// Is the pending request still associated with an active child (or
    /// an ordinary non-child realm)? Call before each module fetch round.
    pub fn pending_module_load_allowed(&mut self, dom: &mut Dom, id: u64) -> bool {
        if let Some(script) = self.pending_frame_modules.get(&id).copied() {
            return self.current_frame_module(dom, script)
                && self.nested_module_owner_allowed(dom, script.realm);
        }
        let Some(state) = self.pending_module_imports.get(&id) else {
            return false;
        };
        let owner = state.nested_owner;
        let target_owner = self.nested_module_owner(state.realm);
        owner.is_none_or(|owner| self.nested_module_owner_allowed(dom, owner))
            && target_owner.is_none_or(|owner| self.nested_module_owner_allowed(dom, owner))
    }

    /// Reuse a graph only after the embedding has resolved its exact URL
    /// and verified the original child's authority. Returning false leaves
    /// the ordinary network graph in charge of this request.
    pub fn reuse_child_module_graph(&mut self, dom: &mut Dom, id: u64, exact_url: &str) -> bool {
        if !self.pending_module_load_allowed(dom, id) {
            self.reject_dynamic_import(id, "nested module import no longer has an active context");
            return true;
        }
        let Some(state) = self.pending_module_imports.get(&id) else {
            return false;
        };
        // ShadowRealms, workers and the root import map remain independent.
        if state.nested_owner != Some(state.realm) || exact_url.len() > MAX_CHILD_MODULE_URL_BYTES {
            return false;
        }
        let key = ChildModuleKey {
            realm: state.realm.0,
            url: exact_url.to_owned(),
        };
        match self.child_module_loads.get_mut(&key) {
            Some(ChildModuleLoad::Loading { leader, followers }) => {
                if *leader == id {
                    return false;
                }
                if !followers.contains(&id) {
                    followers.push(id);
                }
                return true;
            }
            Some(ChildModuleLoad::ParseError(reason)) => {
                let reason = reason.clone();
                self.settle_shared_module_rejection(id, &reason);
                return true;
            }
            Some(ChildModuleLoad::Loaded(entry)) => {
                let entry = entry.clone();
                let realm = state.realm;
                if self.with_realm(realm, |runtime| runtime.modules().contains_key(&entry)) {
                    let _ = self.resolve_dynamic_import(dom, id, &entry, &[]);
                    return true;
                }
                // A released realm/module table cannot be revived by a
                // cached identifier.
                self.child_module_loads.remove(&key);
            }
            None => {}
        }
        if self.child_module_loads.len() < MAX_CHILD_MODULE_KEYS
            && let Some(state) = self.pending_module_imports.get_mut(&id)
        {
            state.shared_key = Some(key.clone());
            self.child_module_loads.insert(
                key,
                ChildModuleLoad::Loading {
                    leader: id,
                    followers: Vec::new(),
                },
            );
        }
        false
    }

    fn take_child_module_group(&mut self, id: u64) -> Option<(ChildModuleKey, Vec<u64>)> {
        let key = self.pending_module_imports.get(&id)?.shared_key.clone()?;
        if !matches!(self.child_module_loads.get(&key),
            Some(ChildModuleLoad::Loading { leader, .. }) if *leader == id)
        {
            return None;
        }
        match self.child_module_loads.remove(&key) {
            Some(ChildModuleLoad::Loading { followers, .. }) => Some((key, followers)),
            _ => unreachable!("the same request owns the loading graph"),
        }
    }

    fn settle_shared_module_rejection(&mut self, id: u64, reason: &JsValue) {
        let Some(state) = self.pending_module_imports.remove(&id) else {
            return;
        };
        self.with_realm(state.realm, |runtime| {
            runtime.reject_promise(state.promise, reason);
        });
        self.pending_module_targets.remove(&id);
    }

    /// Finish one asynchronous dynamic import after its graph was fetched.
    ///
    /// Every unit is declared before linking, so a link failure rejects the
    /// import's promise exactly like a synchronous loader failure.
    /// # Errors
    /// Graph declaration, link and evaluation failures reject the import
    /// promise in the realm that initiated the load.
    pub fn resolve_dynamic_import(
        &mut self,
        dom: &mut Dom,
        id: u64,
        entry_key: &str,
        units: &[DynamicModuleUnit],
    ) -> Result<(), JsError> {
        if !self.pending_module_load_allowed(dom, id) {
            self.reject_dynamic_import(id, "nested module import no longer has an active context");
            return Ok(());
        }
        if let Some(script) = self.pending_frame_modules.remove(&id) {
            self.resolve_frame_module(dom, script, entry_key, units);
            return Ok(());
        }
        let shared = self.take_child_module_group(id);
        let declared = self.resolve_dynamic_import_one(dom, id, entry_key, units);
        if let Some((key, followers)) = shared {
            for follower in followers {
                if self.pending_module_load_allowed(dom, follower) {
                    // The real graph was fetched once. Each promise keeps its
                    // own phase and still receives its own settlement.
                    self.resolve_dynamic_import_one(dom, follower, entry_key, units);
                } else {
                    self.reject_dynamic_import(
                        follower,
                        "nested module import no longer has an active context",
                    );
                }
            }
            if declared && self.nested_module_owner_allowed(dom, RealmId(key.realm)) {
                self.child_module_loads
                    .insert(key, ChildModuleLoad::Loaded(entry_key.to_owned()));
            }
        }
        Ok(())
    }

    fn resolve_dynamic_import_one(
        &mut self,
        dom: &mut Dom,
        id: u64,
        entry_key: &str,
        units: &[DynamicModuleUnit],
    ) -> bool {
        let Some(state) = self.pending_module_imports.remove(&id) else {
            return false;
        };
        let declared = self.with_realm(state.realm, |runtime| {
            let mut declared = false;
            let result = (|| {
                for unit in units {
                    if !runtime.modules().contains_key(&unit.key) {
                        runtime.declare_module(
                            &unit.key,
                            &unit.compiled,
                            unit.resolutions.clone(),
                        )?;
                    }
                }
                declared = runtime.modules().contains_key(entry_key);
                runtime.continue_dynamic_import(
                    dom,
                    entry_key,
                    state.promise,
                    state.object,
                    state.phase,
                )
            })();
            if let Err(error) = result {
                let reason = runtime.error_value(&error);
                runtime.reject_promise(state.promise, &reason);
            }
            declared
        });
        self.pending_module_targets.remove(&id);
        declared
    }

    /// Reject one asynchronous dynamic import (fetch, decode or resolution
    /// failure) with a `TypeError`.
    pub fn reject_dynamic_import(&mut self, id: u64, message: impl Into<String>) {
        self.reject_dynamic_import_error(id, &JsError::type_error(message));
    }

    /// Reject with the actual error from module parsing or linking, rather
    /// than misclassifying every failure as a network `TypeError`.
    pub fn reject_dynamic_import_error(&mut self, id: u64, error: &JsError) {
        if let Some(script) = self.pending_frame_modules.remove(&id) {
            self.schedule_frame_module_finished(
                script,
                super::nested::FrameModuleResult::Failed(error.clone()),
            );
            return;
        }
        let shared = self.take_child_module_group(id);
        if let Some((key, followers)) = shared {
            if error.kind() == crate::JsErrorKind::Syntax {
                // A module script's parse error is its actual exception
                // object. All imports of that same parsed module see it;
                // transport errors instead create a fresh TypeError.
                let reason =
                    self.with_realm(RealmId(key.realm), |runtime| runtime.error_value(error));
                self.child_module_loads
                    .insert(key, ChildModuleLoad::ParseError(reason.clone()));
                self.settle_shared_module_rejection(id, &reason);
                for follower in followers {
                    self.settle_shared_module_rejection(follower, &reason);
                }
            } else {
                self.reject_dynamic_import_one(id, error);
                for follower in followers {
                    self.reject_dynamic_import_one(follower, error);
                }
            }
        } else {
            self.reject_dynamic_import_one(id, error);
        }
    }

    fn reject_dynamic_import_one(&mut self, id: u64, error: &JsError) {
        let Some(state) = self.pending_module_imports.remove(&id) else {
            return;
        };
        self.with_realm(state.realm, |runtime| {
            let reason = runtime.error_value(error);
            runtime.reject_promise(state.promise, &reason);
        });
        self.pending_module_targets.remove(&id);
    }

    pub(super) fn begin_frame_module(
        &mut self,
        dom: &mut Dom,
        script: super::nested::FrameModuleScript,
        url: Option<url::Url>,
        inline_source: Option<String>,
    ) {
        use super::nested::FrameModuleResult;
        let Some((_, origin)) = self
            .with_realm(script.realm, |runtime| runtime.nested_module_scope(dom))
            .ok()
            .flatten()
        else {
            self.schedule_frame_module_finished(
                script,
                FrameModuleResult::Failed(JsError::type_error(
                    "module script blocked by document policy",
                )),
            );
            return;
        };
        let base = self.contexts[script.realm.0].base.clone();
        let referrer = base.to_string();
        let (specifier, inline_module) = if let Some(source) = inline_source {
            if source.len() > self.limits.max_source_bytes {
                self.schedule_frame_module_finished(
                    script,
                    FrameModuleResult::Failed(JsError::resource(
                        "inline module exceeds script source limit",
                    )),
                );
                return;
            }
            let key = format!("{base}#render-inline-module-{}", script.node.as_u64());
            (referrer.clone(), Some(InlineModuleSource { key, source }))
        } else if let Some(url) = url {
            (url.to_string(), None)
        } else {
            self.schedule_frame_module_finished(
                script,
                FrameModuleResult::Failed(JsError::type_error("invalid module script URL")),
            );
            return;
        };
        let id = self.next_module_load_id;
        self.next_module_load_id = self.next_module_load_id.saturating_add(1);
        self.pending_frame_modules.insert(id, script);
        self.pending_module_loads.push(PendingModuleLoad {
            id,
            referrer,
            specifier,
            attributes: Vec::new(),
            nested_origin: Some(origin),
            inline_module,
        });
    }

    fn resolve_frame_module(
        &mut self,
        dom: &mut Dom,
        script: super::nested::FrameModuleScript,
        entry_key: &str,
        units: &[DynamicModuleUnit],
    ) {
        use super::nested::FrameModuleResult;
        let result = self.with_realm(script.realm, |runtime| {
            let result = (|| {
                for unit in units {
                    if !runtime.modules().contains_key(&unit.key) {
                        runtime.declare_module(
                            &unit.key,
                            &unit.compiled,
                            unit.resolutions.clone(),
                        )?;
                    }
                }
                runtime.link_module(entry_key)?;
                runtime.active_script_kinds.push(true);
                let evaluation = runtime.module_evaluate(dom, entry_key);
                runtime.active_script_kinds.pop();
                let evaluation = evaluation?;
                // Reporting the evaluation rejection is separate from the
                // element's load event; top-level await may remain pending.
                let handler = runtime.native_callable(ObjectHost::FrameModuleRejection {
                    frame: script.frame,
                    generation: script.generation,
                    realm: script.realm,
                });
                runtime.perform_then(evaluation, None, Some(handler), None)
            })();
            runtime.queue_mutation_deliveries(dom);
            result
        });
        self.schedule_frame_module_finished(
            script,
            result.map_or_else(FrameModuleResult::Failed, |()| FrameModuleResult::Evaluated),
        );
    }

    pub(super) fn frame_module_rejection(
        &mut self,
        dom: &mut Dom,
        frame: render_dom::NodeId,
        generation: u64,
        realm: RealmId,
        error: JsValue,
    ) {
        let script = super::nested::FrameModuleScript {
            frame,
            generation,
            realm,
            node: frame,
            external: false,
        };
        if self.current_frame_module(dom, script) {
            self.report_uncaught_error(dom, &JsError::thrown(error));
        }
    }

    /// `ContinueDynamicImport`'s `onLoadFulfilled` (ECMA-262 13.3.10.1): link the
    /// loaded `module`, then settle `promise` according to the import's `phase`.
    pub(super) fn continue_dynamic_import(
        &mut self,
        dom: &mut Dom,
        module: &str,
        promise: usize,
        object: ObjectId,
        phase: ImportPhase,
    ) -> Result<(), JsError> {
        let linked = self.link_module(module);
        let reason = match (linked, phase) {
            (Err(error), _) => Some(error),
            // A source-text module has no source object to hand over.
            (Ok(()), ImportPhase::Source) => Some(JsError::syntax(
                format!("module {module:?} has no source phase import"),
                0,
            )),
            (Ok(()), ImportPhase::Defer) => {
                let namespace = self.module_namespace(module, true)?;
                self.resolve_promise_with(dom, promise, &JsValue::Object(namespace))?;
                return Ok(());
            }
            (Ok(()), ImportPhase::Evaluation) => None,
        };
        if let Some(error) = reason {
            let reason = self.error_value(&error);
            self.reject_promise(promise, &reason);
            return Ok(());
        }
        let evaluation = self.module_evaluate(dom, module)?;
        let namespace = self.native_callable(ObjectHost::ModuleNamespaceOf {
            module: module.to_owned(),
            deferred: false,
        });
        self.perform_then(
            evaluation,
            Some(namespace),
            None,
            Some(PromiseCapability::Record { promise, object }),
        )
    }

    /// `GetModuleNamespace` (ECMA-262 16.2.1.6.3): the namespace object of
    /// `module`, created once with the exports that resolve unambiguously. A
    /// `deferred` one is the separate object `import defer` sees.
    pub(super) fn module_namespace(
        &mut self,
        module: &str,
        deferred: bool,
    ) -> Result<ObjectId, JsError> {
        let cached = self.modules().get(module).and_then(|record| {
            if deferred {
                record.deferred_namespace
            } else {
                record.namespace
            }
        });
        if let Some(namespace) = cached {
            return Ok(namespace);
        }
        let namespace = self.realm.create_object(None);
        // Recorded before the exports are read, so a cycle of `export * as` finds it.
        if let Some(record) = self.modules_mut().get_mut(module) {
            if deferred {
                record.deferred_namespace = Some(namespace);
            } else {
                record.namespace = Some(namespace);
            }
        }
        let mut names = BTreeSet::new();
        self.export_names(module, &mut BTreeSet::new(), &mut names);
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
        let mut exports = Vec::new();
        for name in names {
            match self.resolve_export(module, &name, &mut Vec::new()) {
                Resolution::Binding { module, local } => {
                    let environment = self.modules()[&module].environment.clone();
                    exports.push((name, NamespaceExport::Binding { environment, local }));
                }
                Resolution::Namespace(target) => {
                    let target = self.module_namespace(&target, false)?;
                    exports.push((name, NamespaceExport::Namespace(target)));
                }
                Resolution::Null | Resolution::Ambiguous => {}
            }
        }
        self.realm
            .make_module_namespace(namespace, module, deferred, exports);
        Ok(namespace)
    }

    /// `GetExportedNames` (ECMA-262 16.2.1.6.2): the names `module` exports,
    /// including those of its `export *` modules. `visited` bounds the walk.
    fn export_names(
        &self,
        module: &str,
        visited: &mut BTreeSet<String>,
        names: &mut BTreeSet<String>,
    ) {
        if !visited.insert(module.to_owned()) {
            return;
        }
        let Some(record) = self.modules().get(module) else {
            return;
        };
        names.extend(
            record
                .info
                .local_exports
                .iter()
                .map(|(name, _)| name.clone()),
        );
        names.extend(
            record
                .info
                .indirect_exports
                .iter()
                .map(|export| export.exported.clone()),
        );
        for request in &record.info.star_exports {
            let mut inherited = BTreeSet::new();
            self.export_names(&record.resolutions[request], visited, &mut inherited);
            inherited.remove("default");
            names.extend(inherited);
        }
    }

    /// `ResolveExport` (ECMA-262 16.2.1.6.2): where `name` of `module` resolves,
    /// following re-exports. `resolve_set` holds the `(module, name)` pairs being
    /// resolved already, so a cycle resolves to nothing.
    fn resolve_export(
        &self,
        module: &str,
        name: &str,
        resolve_set: &mut Vec<(String, String)>,
    ) -> Resolution {
        if resolve_set
            .iter()
            .any(|(seen_module, seen_name)| seen_module == module && seen_name == name)
        {
            return Resolution::Null;
        }
        resolve_set.push((module.to_owned(), name.to_owned()));
        let Some(record) = self.modules().get(module) else {
            return Resolution::Null;
        };
        for (exported, local) in &record.info.local_exports {
            if exported == name {
                // An export of an imported binding is an indirect export.
                let import = record.environment.borrow().imports.get(local).cloned();
                return match import {
                    Some(import) => self.resolve_export(&import.module, &import.name, resolve_set),
                    None => Resolution::Binding {
                        module: module.to_owned(),
                        local: local.clone(),
                    },
                };
            }
        }
        for indirect in &record.info.indirect_exports {
            if indirect.exported == name {
                let target = record.resolutions[&indirect.request].clone();
                return match &indirect.imported {
                    ImportName::Namespace => Resolution::Namespace(target),
                    ImportName::Named(imported) => {
                        self.resolve_export(&target, imported, resolve_set)
                    }
                };
            }
        }
        if name == "default" {
            return Resolution::Null;
        }
        let mut star = Resolution::Null;
        for request in &record.info.star_exports {
            let target = record.resolutions[request].clone();
            match self.resolve_export(&target, name, resolve_set) {
                Resolution::Ambiguous => return Resolution::Ambiguous,
                Resolution::Null => {}
                found => match &star {
                    Resolution::Null => star = found,
                    existing if *existing == found => {}
                    _ => return Resolution::Ambiguous,
                },
            }
        }
        star
    }

    /// The modules `module` requests, in source order, each once.
    fn requested_modules(&self, module: &str) -> Vec<String> {
        self.modules().get(module).map_or_else(Vec::new, |record| {
            record
                .info
                .requests
                .iter()
                .filter_map(|request| record.resolutions.get(request).cloned())
                .collect()
        })
    }

    /// The modules that `InnerModuleEvaluation` visits for `module`, in order
    /// (ECMA-262 16.2.1.5.3.1 step 7): a deferred request contributes the
    /// asynchronous modules it transitively depends on, and an ordinary one the
    /// module itself.
    fn evaluation_list(&self, module: &str) -> Vec<String> {
        let Some(record) = self.modules().get(module) else {
            return Vec::new();
        };
        let mut list: Vec<String> = Vec::new();
        for (request, phase) in &record.info.request_phases {
            let Some(required) = record.resolutions.get(request) else {
                continue;
            };
            if *phase == ImportPhase::Defer {
                for additional in self.gather_asynchronous_dependencies(required, &mut Vec::new()) {
                    if !list.contains(&additional) {
                        list.push(additional);
                    }
                }
            } else if !list.contains(required) {
                list.push(required.clone());
            }
        }
        list
    }

    /// `GatherAsynchronousTransitiveDependencies` (ECMA-262 16.2.1.5.3.1): the
    /// modules with top-level `await` that `module` depends on, not reached through
    /// another such module, that are not yet evaluated.
    fn gather_asynchronous_dependencies(
        &self,
        module: &str,
        seen: &mut Vec<String>,
    ) -> Vec<String> {
        let mut result = Vec::new();
        if seen.iter().any(|member| member == module) {
            return result;
        }
        seen.push(module.to_owned());
        let Some(record) = self.modules().get(module) else {
            return result;
        };
        if matches!(record.status, Status::Evaluating | Status::Evaluated) {
            return result;
        }
        if record.has_tla {
            result.push(module.to_owned());
            return result;
        }
        for required in self.requested_modules(module) {
            for member in self.gather_asynchronous_dependencies(&required, seen) {
                if !result.contains(&member) {
                    result.push(member);
                }
            }
        }
        result
    }

    /// The cycle root of `module`, or `module` itself before it has one.
    fn cycle_root_of(&self, module: &str) -> String {
        self.modules()
            .get(module)
            .and_then(|record| record.cycle_root.clone())
            .unwrap_or_else(|| module.to_owned())
    }

    /// `InnerModuleLinking` (ECMA-262 16.2.1.5.1.1).
    fn inner_module_linking(
        &mut self,
        key: &str,
        stack: &mut Vec<String>,
        mut index: usize,
    ) -> Result<usize, JsError> {
        let Some(status) = self.modules().get(key).map(|record| record.status) else {
            return Err(JsError::reference(format!(
                "module {key:?} is not declared"
            )));
        };
        if status != Status::Unlinked {
            return Ok(index);
        }
        if let Some(record) = self.modules_mut().get_mut(key) {
            record.status = Status::Linking;
            record.dfs_index = index;
            record.dfs_ancestor_index = index;
        }
        index += 1;
        stack.push(key.to_owned());
        for required in self.requested_modules(key) {
            index = self.inner_module_linking(&required, stack, index)?;
            let dependency = self
                .modules()
                .get(&required)
                .map(|record| (record.status, record.dfs_ancestor_index));
            if let Some((Status::Linking, ancestor)) = dependency
                && let Some(record) = self.modules_mut().get_mut(key)
            {
                record.dfs_ancestor_index = record.dfs_ancestor_index.min(ancestor);
            }
        }
        self.initialize_environment(key)?;
        let is_root = self
            .modules()
            .get(key)
            .is_some_and(|record| record.dfs_ancestor_index == record.dfs_index);
        if is_root {
            pop_component(stack, key, |member| {
                if let Some(record) = self.modules_mut().get_mut(member) {
                    record.status = Status::Linked;
                }
            });
        }
        Ok(index)
    }

    /// `InitializeEnvironment` (ECMA-262 16.2.1.6.4): every indirect export and
    /// named import must resolve to one binding, and namespace imports are bound.
    fn initialize_environment(&mut self, key: &str) -> Result<(), JsError> {
        let (info, environment) = {
            let record = &self.modules()[key];
            (Arc::clone(&record.info), Rc::clone(&record.environment))
        };
        for export in &info.indirect_exports {
            match self.resolve_export(key, &export.exported, &mut Vec::new()) {
                Resolution::Null | Resolution::Ambiguous => {
                    return Err(JsError::syntax(
                        format!(
                            "export {:?} does not resolve to a unique binding",
                            export.exported
                        ),
                        0,
                    ));
                }
                Resolution::Namespace(target) => {
                    self.module_namespace(&target, false)?;
                }
                Resolution::Binding { .. } => {}
            }
        }
        for entry in &info.imports {
            let target = self.modules()[key].resolutions[&entry.request].clone();
            if entry.phase == ImportPhase::Source {
                return Err(JsError::syntax(
                    format!("module {target:?} has no source phase import"),
                    0,
                ));
            }
            match &entry.imported {
                ImportName::Named(name) => {
                    match self.resolve_export(&target, name, &mut Vec::new()) {
                        Resolution::Null | Resolution::Ambiguous => {
                            return Err(JsError::syntax(
                                format!(
                                    "module {target:?} does not provide an export named {name:?}"
                                ),
                                0,
                            ));
                        }
                        // A namespace re-export is read through its namespace object, which must exist.
                        Resolution::Namespace(namespace) => {
                            self.module_namespace(&namespace, false)?;
                        }
                        Resolution::Binding { .. } => {}
                    }
                }
                ImportName::Namespace => {
                    let deferred = entry.phase == ImportPhase::Defer;
                    let namespace = self.module_namespace(&target, deferred)?;
                    if let Some(binding) = environment
                        .borrow_mut()
                        .bindings
                        .get_mut(entry.local.as_str())
                    {
                        binding.value = JsValue::Object(namespace);
                        binding.initialized = true;
                    }
                }
            }
        }
        Ok(())
    }

    /// Evaluate (ECMA-262 16.2.1.5.3.1): the promise of module `key`'s
    /// evaluation, started on the first call. A failure, synchronous or not,
    /// rejects it and is recorded on the module.
    fn module_evaluate(&mut self, dom: &mut Dom, key: &str) -> Result<usize, JsError> {
        let root = match self.modules().get(key).map(|record| record.status) {
            Some(Status::EvaluatingAsync | Status::Evaluated) => self.cycle_root_of(key),
            _ => key.to_owned(),
        };
        if let Some(promise) = self
            .modules()
            .get(&root)
            .and_then(|record| record.top_level_capability)
        {
            return Ok(promise);
        }
        let (promise, _) = self.create_promise_record()?;
        if let Some(record) = self.modules_mut().get_mut(&root) {
            record.top_level_capability = Some(promise);
        }
        let mut stack = Vec::new();
        if let Err(error) = self.inner_module_evaluation(dom, &root, &mut stack, 0) {
            for member in &stack {
                if let Some(record) = self.modules_mut().get_mut(member) {
                    record.status = Status::Evaluated;
                    record.evaluation_error = Some(error.clone());
                }
            }
            let reason = self.error_value(&error);
            self.reject_promise(promise, &reason);
        } else {
            let asynchronous = self
                .modules()
                .get(&root)
                .is_some_and(|record| record.async_evaluation);
            if !asynchronous {
                self.resolve_promise(promise, &JsValue::Undefined);
            }
        }
        Ok(promise)
    }

    /// `InnerModuleEvaluation` (ECMA-262 16.2.1.5.3.1).
    fn inner_module_evaluation(
        &mut self,
        dom: &mut Dom,
        key: &str,
        stack: &mut Vec<String>,
        mut index: usize,
    ) -> Result<usize, JsError> {
        let Some(record) = self.modules().get(key) else {
            return Err(JsError::reference(format!(
                "module {key:?} is not declared"
            )));
        };
        match record.status {
            Status::EvaluatingAsync | Status::Evaluated => {
                return match &record.evaluation_error {
                    Some(error) => Err(error.clone()),
                    None => Ok(index),
                };
            }
            Status::Evaluating => return Ok(index),
            Status::Unlinked | Status::Linking => {
                return Err(JsError::type_error(format!("module {key:?} is not linked")));
            }
            Status::Linked => {}
        }
        if let Some(record) = self.modules_mut().get_mut(key) {
            record.status = Status::Evaluating;
            record.dfs_index = index;
            record.dfs_ancestor_index = index;
            record.pending_async_dependencies = 0;
        }
        index += 1;
        stack.push(key.to_owned());
        for required in self.evaluation_list(key) {
            index = self.inner_module_evaluation(dom, &required, stack, index)?;
            let Some((status, ancestor)) = self
                .modules()
                .get(&required)
                .map(|record| (record.status, record.dfs_ancestor_index))
            else {
                continue;
            };
            let mut dependency = required.clone();
            if status == Status::Evaluating {
                if let Some(record) = self.modules_mut().get_mut(key) {
                    record.dfs_ancestor_index = record.dfs_ancestor_index.min(ancestor);
                }
            } else {
                dependency = self.cycle_root_of(&required);
                if let Some(error) = self
                    .modules()
                    .get(&dependency)
                    .and_then(|root| root.evaluation_error.clone())
                {
                    return Err(error);
                }
            }
            let asynchronous = self
                .modules()
                .get(&dependency)
                .is_some_and(|record| record.async_evaluation);
            if asynchronous {
                if let Some(root) = self.modules_mut().get_mut(&dependency) {
                    root.async_parent_modules.push(key.to_owned());
                }
                if let Some(record) = self.modules_mut().get_mut(key) {
                    record.pending_async_dependencies += 1;
                }
            }
        }
        let (pending, has_tla) = self.modules().get(key).map_or((0, false), |record| {
            (record.pending_async_dependencies, record.has_tla)
        });
        if pending > 0 || has_tla {
            self.async_evaluation_count += 1;
            let order = self.async_evaluation_count;
            if let Some(record) = self.modules_mut().get_mut(key) {
                record.async_evaluation = true;
                record.async_order = order;
            }
            if pending == 0 {
                self.execute_async_module(dom, key);
            }
        } else {
            self.execute_module(dom, key)?;
        }
        let is_root = self
            .modules()
            .get(key)
            .is_some_and(|record| record.dfs_ancestor_index == record.dfs_index);
        if is_root {
            pop_component(stack, key, |member| {
                if let Some(record) = self.modules_mut().get_mut(member) {
                    record.status = if record.async_evaluation {
                        Status::EvaluatingAsync
                    } else {
                        Status::Evaluated
                    };
                    record.cycle_root = Some(key.to_owned());
                }
            });
        }
        Ok(index)
    }

    /// `ReadyForSyncExecution` (import defer): whether `module` and its dependencies
    /// can be evaluated now without suspending.
    fn ready_for_sync_execution(&self, module: &str, seen: &mut Vec<String>) -> bool {
        if seen.iter().any(|member| member == module) {
            return true;
        }
        seen.push(module.to_owned());
        let Some(record) = self.modules().get(module) else {
            return false;
        };
        match record.status {
            Status::Evaluated => return true,
            Status::Evaluating | Status::EvaluatingAsync => return false,
            Status::Unlinked | Status::Linking | Status::Linked => {}
        }
        if record.has_tla {
            return false;
        }
        self.requested_modules(module)
            .iter()
            .all(|required| self.ready_for_sync_execution(required, seen))
    }

    /// `EnsureDeferredNamespaceEvaluation` (import defer): a string-keyed operation
    /// on a deferred namespace evaluates its module first. `key` is `None` for an
    /// operation on the object's keys, which always triggers. `"then"` never does,
    /// so a thenable check on a namespace does not run the module.
    pub(super) fn ensure_deferred_namespace(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        key: Option<&str>,
    ) -> Result<(), JsError> {
        if key == Some("then") {
            return Ok(());
        }
        // The namespace's module belongs to the realm the namespace was made in,
        // so its evaluation runs there.
        let realm = self.realm.object_realm(object);
        if realm != self.realm.current_realm() {
            return self.with_realm(realm, |runtime| {
                runtime.ensure_deferred_namespace(dom, object, key)
            });
        }
        let Some(module) = self.realm.deferred_namespace_module(object) else {
            return Ok(());
        };
        let status = self
            .modules()
            .get(&module)
            .map(|record| (record.status, record.evaluation_error.clone()));
        match status {
            // An evaluated module answers with its evaluation error, which EvaluateSync throws.
            Some((Status::Evaluated, error)) => return error.map_or(Ok(()), Err),
            None => return Ok(()),
            Some(_) => {}
        }
        if !self.ready_for_sync_execution(&module, &mut Vec::new()) {
            return Err(JsError::type_error(format!(
                "cannot evaluate deferred module {module:?} synchronously: it or a dependency awaits"
            )));
        }
        // EvaluateSync: the evaluation is complete, so its promise is settled.
        let promise = self.module_evaluate(dom, &module)?;
        match self
            .promises
            .get(promise)
            .map(|record| record.state.clone())
        {
            Some(PromiseState::Rejected(reason)) => Err(JsError::thrown(reason)),
            _ => Ok(()),
        }
    }

    /// A read that begins at `start` and walks up the prototype chain (ECMA-262
    /// 10.1.8.1 OrdinaryGet): a deferred namespace the walk reaches before a
    /// property holder is triggered, as the read is handed to its [[Get]].
    pub(super) fn ensure_deferred_read(
        &mut self,
        dom: &mut Dom,
        start: Option<ObjectId>,
        key: &str,
    ) -> Result<(), JsError> {
        let mut candidate = start;
        while let Some(ancestor) = candidate {
            if self.realm.deferred_namespace_module(ancestor).is_some() {
                return self.ensure_deferred_namespace(dom, ancestor, Some(key));
            }
            if self.realm.own_property(ancestor, key).is_some() {
                return Ok(());
            }
            candidate = self.realm.get_prototype(ancestor);
        }
        Ok(())
    }

    /// `ExecuteModule` (ECMA-262 16.2.1.5.3.1 step 9) for a module without
    /// top-level `await`: run its body now.
    fn execute_module(&mut self, dom: &mut Dom, key: &str) -> Result<(), JsError> {
        let Some(record) = self.modules().get(key) else {
            return Err(JsError::reference(format!(
                "module {key:?} is not declared"
            )));
        };
        let environment = record.environment.clone();
        let statements = record.statements.clone();
        self.source_line_starts = build_line_starts(&record.source);
        let suspended = self.suspend_scopes();
        let saved = std::mem::replace(&mut self.environment, vec![Rc::clone(&environment)]);
        // Module code is strict (ECMA-262 11.2.2) and has no class frame of its own.
        let previous_root_strict = std::mem::replace(&mut self.root_strict, true);
        let completion = self.evaluate_statements(dom, &statements);
        self.root_strict = previous_root_strict;
        // The module's own `using` resources are disposed when its body is left.
        let completion = self.dispose_scope(dom, &environment, completion);
        self.environment = saved;
        self.resume_scopes(suspended);
        completion
            .map(|_| ())
            .map_err(|error| self.position_error(error))
    }

    /// `ExecuteAsyncModule` (ECMA-262 16.2.1.5.3.2): run the body of a module with
    /// top-level `await` as a coroutine. Its completion settles the module.
    fn execute_async_module(&mut self, dom: &mut Dom, key: &str) {
        let Ok((promise, _)) = self.create_promise_record() else {
            return;
        };
        let fulfilled = self.native_callable(ObjectHost::AsyncModuleStep {
            module: key.to_owned(),
            rejected: false,
        });
        let rejected = self.native_callable(ObjectHost::AsyncModuleStep {
            module: key.to_owned(),
            rejected: true,
        });
        let _ = self.perform_then(promise, Some(fulfilled), Some(rejected), None);
        let Some(record) = self.modules().get(key) else {
            return;
        };
        let environment = record.environment.clone();
        let statements = record.statements.clone();
        self.source_line_starts = build_line_starts(&record.source);
        match Compiler::compile(&statements, false) {
            Ok(code) => self.start_module_coroutine(dom, Rc::new(code), environment, promise, key),
            Err(error) => self.async_module_execution_rejected(key, &error),
        }
    }

    /// `AsyncModuleExecutionFulfilled` (ECMA-262 16.2.1.5.3.3).
    fn async_module_execution_fulfilled(&mut self, dom: &mut Dom, key: &str) {
        let Some(record) = self.modules_mut().get_mut(key) else {
            return;
        };
        if record.status == Status::Evaluated {
            return;
        }
        record.async_evaluation = false;
        record.status = Status::Evaluated;
        let capability = record.top_level_capability;
        if let Some(promise) = capability {
            self.resolve_promise(promise, &JsValue::Undefined);
        }
        let mut exec_list = Vec::new();
        self.gather_available_ancestors(key, &mut exec_list);
        exec_list.sort_by_key(|member| {
            self.modules()
                .get(member)
                .map_or(0, |record| record.async_order)
        });
        for member in exec_list {
            let Some((status, has_tla)) = self
                .modules()
                .get(&member)
                .map(|record| (record.status, record.has_tla))
            else {
                continue;
            };
            if status == Status::Evaluated {
                continue;
            }
            if has_tla {
                self.execute_async_module(dom, &member);
                continue;
            }
            if let Err(error) = self.execute_module(dom, &member) {
                self.async_module_execution_rejected(&member, &error);
            } else {
                let capability = self.modules_mut().get_mut(&member).and_then(|record| {
                    record.async_evaluation = false;
                    record.status = Status::Evaluated;
                    record.top_level_capability
                });
                if let Some(promise) = capability {
                    self.resolve_promise(promise, &JsValue::Undefined);
                }
            }
        }
    }

    /// `AsyncModuleExecutionRejected` (ECMA-262 16.2.1.5.3.4).
    fn async_module_execution_rejected(&mut self, key: &str, error: &JsError) {
        let Some(record) = self.modules_mut().get_mut(key) else {
            return;
        };
        if record.status == Status::Evaluated {
            return;
        }
        record.evaluation_error = Some(error.clone());
        record.status = Status::Evaluated;
        let parents = record.async_parent_modules.clone();
        let capability = record.top_level_capability;
        for parent in parents {
            self.async_module_execution_rejected(&parent, error);
        }
        if let Some(promise) = capability {
            let reason = self.error_value(error);
            self.reject_promise(promise, &reason);
        }
    }

    /// `GatherAvailableAncestors` (ECMA-262 16.2.1.5.3.3): the asynchronously
    /// evaluating modules that `module` was the last pending dependency of.
    fn gather_available_ancestors(&mut self, module: &str, exec_list: &mut Vec<String>) {
        let parents = self
            .modules()
            .get(module)
            .map_or_else(Vec::new, |record| record.async_parent_modules.clone());
        for parent in parents {
            let root = self.cycle_root_of(&parent);
            let errored = self
                .modules()
                .get(&root)
                .is_some_and(|record| record.evaluation_error.is_some());
            if exec_list.contains(&parent) || errored {
                continue;
            }
            let Some(record) = self.modules_mut().get_mut(&parent) else {
                continue;
            };
            record.pending_async_dependencies = record.pending_async_dependencies.saturating_sub(1);
            if record.pending_async_dependencies == 0 {
                let has_tla = record.has_tla;
                exec_list.push(parent.clone());
                if !has_tla {
                    self.gather_available_ancestors(&parent, exec_list);
                }
            }
        }
    }

    /// The reaction that completes a module's asynchronous evaluation: its body
    /// settled with `argument`, either fulfilled or rejected.
    pub(super) fn async_module_step(
        &mut self,
        dom: &mut Dom,
        module: &str,
        rejected: bool,
        argument: &JsValue,
    ) {
        if rejected {
            let error = JsError::thrown(argument.clone());
            self.async_module_execution_rejected(module, &error);
        } else {
            self.async_module_execution_fulfilled(dom, module);
        }
    }

    /// A built-in callable whose behaviour is `host`, such as a promise reaction
    /// handler that module code creates.
    fn native_callable(&mut self, host: ObjectHost) -> ObjectId {
        let prototype = self.realm.function_prototype();
        self.realm.allocate_host(Some(prototype), host)
    }

    /// Read an imported binding through to the exporter's current value.
    pub(super) fn read_import(&self, import: &ImportRef) -> Result<JsValue, JsError> {
        match self.resolve_export(&import.module, &import.name, &mut Vec::new()) {
            Resolution::Binding { module, local } => {
                read_binding(&self.modules()[&module].environment, &local)
            }
            Resolution::Namespace(target) => self
                .modules()
                .get(&target)
                .and_then(|record| record.namespace)
                .map(JsValue::Object)
                .ok_or_else(|| JsError::reference("module namespace is not linked yet")),
            Resolution::Null | Resolution::Ambiguous => Err(JsError::syntax(
                format!(
                    "module {:?} does not provide an export named {:?}",
                    import.module, import.name
                ),
                0,
            )),
        }
    }
}

/// Pop the strongly connected component whose root is `root` off the Tarjan
/// stack, calling `visit` for each member (ECMA-262 16.2.1.5.1.1 step 7).
fn pop_component(stack: &mut Vec<String>, root: &str, mut visit: impl FnMut(&str)) {
    while let Some(member) = stack.pop() {
        visit(&member);
        if member == root {
            break;
        }
    }
}

/// The value of an initialized module binding. An uninitialized one raises the
/// `ReferenceError` of its temporal dead zone.
pub(super) fn read_binding(environment: &Environment, local: &str) -> Result<JsValue, JsError> {
    let environment = environment.borrow();
    match environment.binding_value(local) {
        BindingRead::Value(value) => Ok(value),
        BindingRead::Uninitialized => Err(JsError::reference(format!(
            "cannot access {local} before initialization"
        ))),
        BindingRead::Absent => Err(JsError::reference(format!("{local} is not defined"))),
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, BTreeMap, CompiledScript, JsRuntime, Rc};
    use crate::RuntimeLimits;
    use render_html::parse_document;

    #[test]
    fn declared_modules_share_compiled_code_but_own_their_bindings() {
        let mut parsed = parse_document("<!doctype html>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let script = CompiledScript::compile_module(
            "export let count = 0; count += 1;",
            &RuntimeLimits::default(),
        )
        .unwrap();
        for key in ["first", "second"] {
            runtime
                .declare_module(key, &script, BTreeMap::new())
                .unwrap();
            let record = &runtime.modules()[key];
            assert!(Arc::ptr_eq(&record.info, script.module.as_ref().unwrap()));
            assert!(Arc::ptr_eq(&record.statements, &script.statements));
            assert!(Arc::ptr_eq(&record.source, &script.source));
        }
        assert!(!Rc::ptr_eq(
            &runtime.modules()["first"].environment,
            &runtime.modules()["second"].environment
        ));
        drop(script);
        for key in ["first", "second"] {
            runtime.evaluate_module(&mut parsed.dom, key).unwrap();
            assert_eq!(
                super::read_binding(&runtime.modules()[key].environment, "count").unwrap(),
                crate::JsValue::Number(1.0)
            );
        }
    }
}
