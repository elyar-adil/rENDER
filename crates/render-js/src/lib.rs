//! Resource-bounded JavaScript interpreter foundation and direct DOM bindings.
//!
//! This is deliberately a standards-oriented vertical slice, not a claim of
//! ECMAScript conformance. Unsupported syntax produces an explicit error. DOM
//! host objects mutate the existing arena so downstream rendering can consume
//! its [`render_dom::MutationBatch`] without reparsing HTML.

mod annex_b;
mod bigint;
mod fast_hash;
mod float16;
mod lexer;
mod module;
mod parser;
mod regex;
mod runtime;
mod shared_memory;
mod utf16;
mod value;
pub use shared_memory::SharedBufferHandle;
pub use utf16::JsString;

/// Self-contained MP4/H.264 pipeline used by the `HTMLVideoElement` bindings.
/// Copied from `render-core` so this crate stays independent; it depends only
/// on `std` and `mp4parse`, and is consumed by `runtime::builtins::video`.
pub mod video;

/// The embedder seam for `<canvas>` and `OffscreenCanvas` 2D contexts.
pub mod canvas;

use std::error::Error;
use std::fmt;
use std::sync::Arc;

pub use bigint::JsBigInt;
pub use module::{ModuleRequest, ModuleType};
pub use runtime::{
    ConsoleLevel, ConsoleMessage, DocumentLoader, DocumentReadyState, DynamicModuleUnit,
    ElementMetrics, ElementRect, ElementScrollOffsets, FetchCredentials, FetchOutcome,
    FormSubmissionRequest, GeometryHost, GeometrySnapshot, HistoryRequest, JsMicrotask, JsRuntime,
    ModuleLoader, NavigationRequest, PendingFetch, PendingModuleLoad, ScrollRequest, TimerEntry,
    TimerHandler, TimerKind, TimerRequest, ViewportGeometryProjection,
};
pub use value::{JsObject, JsSymbol, JsValue, ObjectId, PropertyDescriptor, Realm, RealmId};

use parser::Statement;

use render_dom::DomRevision;

/// Hard limits applied independently to every script execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeLimits {
    pub max_source_bytes: usize,
    pub max_tokens: usize,
    pub max_statements: usize,
    pub max_execution_steps: usize,
    pub max_call_depth: usize,
    pub max_heap_objects: usize,
    pub max_dom_nodes_created: usize,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            // Real-world bundles (jQuery, analytics, site bundles) routinely
            // exceed 256 KiB; 4 MiB accepts current production entry bundles
            // from sites such as qq.com while the remaining budgets keep each
            // script turn finite.
            max_source_bytes: 4 * 1_024 * 1_024,
            // Minified production bundles run close to one token per source
            // byte (3 MiB zhihu bundles emit ~2.6M tokens), so keep the token
            // budget aligned with the 4 MiB source cap.
            max_tokens: 4 * 1_024 * 1_024,
            max_statements: 131_072,
            // JD's obfuscated `js_security_v3` anti-bot bundle needs about
            // 13M interpreted steps (each AST node visit is a step) and is
            // ordinary work, not a loop: at 30M it completes in well under a
            // second. 50M leaves headroom for similar bundles while still
            // bounding a runaway script.
            max_execution_steps: 50_000_000,
            // React and friends recurse through several framework layers per
            // logical render; 4096 frames keeps that well within the 512 MiB
            // dedicated script stack (~2 KiB of native stack per interpreter
            // frame) while still bounding runaway recursion.
            max_call_depth: 4_096,
            // A page's long-lived object graph is ordinary work, not a leak:
            // Baidu's search result reaches ~131k live objects after a
            // collection. The limit still bounds a runaway script, and the
            // collector grows its next threshold with the live set so a stable
            // graph near the limit does not collect on every allocation.
            max_heap_objects: 524_288,
            max_dom_nodes_created: 16_384,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsErrorKind {
    Syntax,
    Reference,
    Type,
    Dom,
    ResourceLimit,
    Throw,
}

/// The cold, heap-allocated payload of a [`JsError`]. Keeping it behind a
/// pointer leaves `JsError` itself at 16 bytes, so every `Result<T, JsError>`
/// in the tree-walking interpreter returns a small value instead of copying a
/// message String, source position, thrown value and native-error flags on
/// every expression node. Error details are only allocated when an error is
/// actually constructed.
#[derive(Clone, Debug, PartialEq)]
struct JsErrorDetails {
    message: String,
    offset: Option<usize>,
    position: Option<(usize, usize)>,
    thrown: Option<JsValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JsError {
    kind: JsErrorKind,
    details: Option<Box<JsErrorDetails>>,
    /// The DOM failure this error reports, when it came from `render-dom`.
    /// Script sees it as the `DOMException` named for this kind (DOM §2.4).
    dom_kind: Option<render_dom::DomErrorKind>,
    /// Internal control-flow marker for `?.`: the chain ended early at a
    /// nullish base. Never observable: the enclosing optional chain turns it
    /// into `undefined` before any script can see it.
    optional_short_circuit: bool,
}

impl JsError {
    #[must_use]
    pub const fn kind(&self) -> JsErrorKind {
        self.kind
    }

    /// The `render-dom` failure kind behind this error, if any.
    #[must_use]
    pub const fn dom_kind(&self) -> Option<render_dom::DomErrorKind> {
        self.dom_kind
    }

    #[must_use]
    pub fn message(&self) -> &str {
        self.details
            .as_deref()
            .map_or("", |details| details.message.as_str())
    }

    #[must_use]
    pub fn offset(&self) -> Option<usize> {
        self.details.as_deref().and_then(|details| details.offset)
    }

    #[must_use]
    pub fn thrown_value(&self) -> Option<&JsValue> {
        self.details
            .as_deref()
            .and_then(|details| details.thrown.as_ref())
    }

    /// Attach a source offset to an error that does not carry one yet;
    /// the innermost (first-attached) span wins during unwinding.
    pub(crate) fn at_offset(mut self, offset: usize) -> Self {
        if let Some(details) = self.details.as_deref_mut()
            && details.offset.is_none()
        {
            details.offset = Some(offset);
        }
        self
    }

    /// Resolve a byte offset into a human-readable 1-based line and column.
    /// Executing runtimes stamp this once when an error escapes, so every
    /// downstream formatter can show real positions.
    pub(crate) fn at_position(mut self, line: usize, column: usize) -> Self {
        if let Some(details) = self.details.as_deref_mut()
            && details.position.is_none()
        {
            details.position = Some((line, column));
        }
        self
    }

    #[must_use]
    pub fn position(&self) -> Option<(usize, usize)> {
        self.details.as_deref().and_then(|details| details.position)
    }

    fn details(message: String, offset: Option<usize>, thrown: Option<JsValue>) -> JsErrorDetails {
        JsErrorDetails {
            message,
            offset,
            position: None,
            thrown,
        }
    }

    pub(crate) fn new(
        kind: JsErrorKind,
        message: impl Into<String>,
        offset: Option<usize>,
    ) -> Self {
        Self {
            kind,
            details: Some(Box::new(Self::details(message.into(), offset, None))),
            dom_kind: None,
            optional_short_circuit: false,
        }
    }

    /// The error for a `render-dom` failure, keeping its kind so the script
    /// boundary can name the `DOMException` it becomes.
    pub(crate) fn from_dom(error: &render_dom::DomError) -> Self {
        Self {
            dom_kind: Some(error.kind()),
            ..Self::new(JsErrorKind::Dom, error.to_string(), None)
        }
    }

    pub(crate) fn optional_short_circuit() -> Self {
        let mut error = Self::new(JsErrorKind::Throw, "optional chain short-circuit", None);
        error.optional_short_circuit = true;
        error
    }

    pub(crate) fn is_optional_short_circuit(&self) -> bool {
        self.optional_short_circuit
    }

    pub(crate) fn syntax(message: impl Into<String>, offset: usize) -> Self {
        Self::new(JsErrorKind::Syntax, message, Some(offset))
    }

    pub(crate) fn reference(message: impl Into<String>) -> Self {
        Self::new(JsErrorKind::Reference, message, None)
    }

    /// A `TypeError` raised by the host, such as a module loader that cannot
    /// fetch a module it was asked for.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new(JsErrorKind::Type, message, None)
    }

    pub(crate) fn dom(message: impl Into<String>) -> Self {
        Self::new(JsErrorKind::Dom, message, None)
    }

    /// Creates a resource-limit error, as used by embedders reporting
    /// budget exhaustion around script execution.
    #[must_use]
    pub fn resource(message: impl Into<String>) -> Self {
        Self::new(JsErrorKind::ResourceLimit, message, None)
    }

    pub(crate) fn thrown(value: JsValue) -> Self {
        let message = (value.to_js_string()).to_lossy();
        Self {
            kind: JsErrorKind::Throw,
            details: Some(Box::new(Self::details(message, None, Some(value)))),
            dom_kind: None,
            optional_short_circuit: false,
        }
    }

    pub(crate) fn thrown_with_message(value: JsValue, message: impl Into<String>) -> Self {
        Self {
            kind: JsErrorKind::Throw,
            details: Some(Box::new(Self::details(message.into(), None, Some(value)))),
            dom_kind: None,
            optional_short_circuit: false,
        }
    }
}

impl fmt::Display for JsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}: {}", self.kind, self.message())?;
        if let Some((line, column)) = self.position() {
            write!(formatter, " at line {line}, column {column}")?;
        } else if let Some(offset) = self.offset() {
            write!(formatter, " at byte {offset}")?;
        }
        Ok(())
    }
}

impl Error for JsError {}

/// Parsed script reusable across isolated realms.
///
/// Compilation enforces source, token, and statement limits. Execution applies
/// the target runtime's independent step, call-depth, heap, and DOM limits.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledScript {
    /// Original source text, retained so runtimes can resolve error
    /// byte offsets into line/column positions.
    source: Arc<str>,
    /// Share the parser's existing allocation across module graphs and realms.
    /// A slice conversion would copy the entire top-level statement buffer.
    statements: Arc<Vec<Statement>>,
    /// Whether the script's own code is strict mode code (a `"use strict"`
    /// directive prologue, or a module). Strict code throws on assignments that
    /// sloppy code ignores.
    strict: bool,
    /// Import/export tables; `Some` only for scripts compiled as modules.
    module: Option<Arc<module::ModuleInfo>>,
    /// Typed source modules carry parsed data, never generated JavaScript.
    data_module: Option<Arc<runtime::DataModulePayload>>,
    /// The URL the script was loaded from, when the embedder knows it. It
    /// names the script in uncaught-error events and stack frames.
    source_name: Option<String>,
}

impl CompiledScript {
    /// Tokenize and parse one classic script without creating a Realm.
    ///
    /// # Errors
    ///
    /// Returns a typed syntax or resource-limit error. Unsupported syntax is
    /// never ignored or deferred until execution.
    pub fn compile(source: &str, limits: &RuntimeLimits) -> Result<Self, JsError> {
        let tokens = lexer::tokenize(source, limits)?;
        let source = Arc::from(source);
        let (statements, strict) = parser::parse(Arc::clone(&source), tokens, limits)?;
        Ok(Self {
            source,
            statements: Arc::new(statements),
            strict,
            module: None,
            data_module: None,
            source_name: None,
        })
    }

    pub(crate) fn compile_utf16_dynamic_script(
        source: &utf16::JsString,
        limits: &RuntimeLimits,
        parameters_end: usize,
        body_end: usize,
    ) -> Result<Self, JsError> {
        let text = lexer::SourceText::from_js(source);
        let tokens = lexer::tokenize_source_text(&text, limits, false, true)?;
        let source = Arc::from(text.as_str());
        let (statements, strict) = parser::parse_dynamic_function(
            Arc::clone(&source),
            tokens,
            limits,
            parameters_end,
            body_end,
        )?;
        Ok(Self {
            source,
            statements: Arc::new(statements),
            strict,
            module: None,
            data_module: None,
            source_name: None,
        })
    }

    /// Tokenize and parse a module (ECMA-262 §16.2). Imports and exports are
    /// recorded as tables; the rest of the body is ordinary statements.
    ///
    /// # Errors
    ///
    /// Returns a typed syntax or resource-limit error.
    pub fn compile_module(source: &str, limits: &RuntimeLimits) -> Result<Self, JsError> {
        let tokens = lexer::tokenize_module(source, limits)?;
        let source = Arc::from(source);
        let (statements, module) = parser::parse_module(Arc::clone(&source), tokens, limits)?;
        Ok(Self {
            source,
            statements: Arc::new(statements),
            // Module code is always strict (ECMA-262 11.2.2).
            strict: true,
            module: Some(Arc::new(module)),
            data_module: None,
            source_name: None,
        })
    }

    /// Compile a fetched resource using its requested module type.
    /// The data variants export one real default binding and do not interpret
    /// their bytes as executable JavaScript.
    ///
    /// # Errors
    /// Returns a resource-limit error or a syntax error for invalid JSON.
    pub fn compile_module_bytes(
        bytes: &[u8],
        kind: ModuleType,
        limits: &RuntimeLimits,
    ) -> Result<Self, JsError> {
        if bytes.len() > limits.max_source_bytes {
            return Err(JsError::resource(
                "module source exceeds the source byte limit",
            ));
        }
        if kind == ModuleType::JavaScript {
            return Self::compile_module(&String::from_utf8_lossy(bytes), limits);
        }
        let payload = runtime::DataModulePayload::compile(bytes, kind)?;
        let info = module::ModuleInfo {
            local_exports: vec![("default".to_owned(), module::DEFAULT_BINDING.to_owned())],
            ..module::ModuleInfo::default()
        };
        Ok(Self {
            source: Arc::from(""),
            statements: Arc::new(Vec::new()),
            strict: true,
            module: Some(Arc::new(info)),
            data_module: Some(Arc::new(payload)),
            source_name: None,
        })
    }

    /// Records the URL this script was loaded from. Uncaught errors and stack
    /// frames then name the script instead of the document.
    pub fn set_source_name(&mut self, name: impl Into<String>) {
        self.source_name = Some(name.into());
    }

    /// The URL recorded by [`Self::set_source_name`], if any.
    #[must_use]
    pub fn source_name(&self) -> Option<&str> {
        self.source_name.as_deref()
    }

    /// Whether the script's code is strict mode code.
    #[must_use]
    pub(crate) fn is_strict(&self) -> bool {
        self.strict
    }

    /// Module specifiers this module imports or re-exports from, in source
    /// order. Empty for classic scripts.
    #[must_use]
    pub fn module_requests(&self) -> &[ModuleRequest] {
        self.module
            .as_ref()
            .map_or(&[], |module| module.requests.as_slice())
    }

    #[must_use]
    pub fn is_module(&self) -> bool {
        self.module.is_some()
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }
}

/// Observable result of running one script.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptOutcome {
    pub value: JsValue,
    pub from_revision: DomRevision,
    pub to_revision: DomRevision,
}

#[cfg(test)]
mod tests {
    use super::{CompiledScript, JsErrorKind, JsRuntime, RuntimeLimits};
    use render_dom::{MutationKind, NodeKind};
    use render_html::parse_document;

    fn element_with_id(dom: &render_dom::Dom, id: &str) -> render_dom::NodeId {
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            if matches!(
                dom.node(node).map(render_dom::Node::kind),
                Some(NodeKind::Element(_))
            ) && dom.attribute(node, "id").ok().flatten() == Some(id)
            {
                return node;
            }
            pending.extend(dom.children(node).unwrap_or_default().iter().rev());
        }
        panic!("test element #{id} should exist");
    }

    #[test]
    fn script_mutates_the_existing_dom_and_journal() {
        let mut parsed =
            parse_document("<!doctype html><html><body><p id='message'>old</p></body></html>");
        let message = element_with_id(&parsed.dom, "message");
        let before = parsed.dom.revision();
        let mut runtime = JsRuntime::new(&parsed.dom);

        let outcome = runtime
            .execute(
                &mut parsed.dom,
                r#"
                    const target = document.getElementById("message");
                    target.textContent = "updated";
                    target.setAttribute("class", "live");
                    const badge = document.createElement("span");
                    badge.textContent = "!";
                    target.appendChild(badge);
                "#,
            )
            .expect("supported DOM script should execute");

        assert_eq!(outcome.from_revision, before);
        assert_eq!(outcome.to_revision, parsed.dom.revision());
        assert!(outcome.to_revision > before);
        assert_eq!(parsed.dom.attribute(message, "class"), Ok(Some("live")));
        let batch = parsed
            .dom
            .mutations_since(before)
            .expect("script mutations should remain in the journal");
        assert!(batch.records.iter().any(|record| matches!(
            record.kind,
            MutationKind::Attribute { target, .. } if target == message
        )));
        assert!(batch.records.iter().any(|record| matches!(
            &record.kind,
            MutationKind::ChildList { target, added, .. }
                if *target == message && !added.is_empty()
        )));
        let text = parsed
            .dom
            .children(message)
            .unwrap_or_default()
            .iter()
            .filter_map(|child| parsed.dom.node(*child))
            .filter_map(|node| match node.kind() {
                NodeKind::Text(value) => Some(value.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, "updated");
    }

    #[test]
    fn compiled_script_clones_share_code_but_keep_independent_source_names() {
        use std::sync::Arc;

        let text = "/* 文 */ function f(名) { return 名; } // ignored";
        let limits = RuntimeLimits::default();
        for script in [
            CompiledScript::compile(text, &limits).unwrap(),
            CompiledScript::compile_module(text, &limits).unwrap(),
        ] {
            let mut cloned = script.clone();
            cloned.set_source_name("https://example.org/copy.js");
            assert_eq!(script.source_name(), None);
            assert_eq!(cloned.source_name(), Some("https://example.org/copy.js"));
            assert!(Arc::ptr_eq(&script.source, &cloned.source));
            assert!(Arc::ptr_eq(&script.statements, &cloned.statements));
            if let Some(info) = &script.module {
                assert!(Arc::ptr_eq(info, cloned.module.as_ref().unwrap()));
            }
            let [super::Statement::Function { source, .. }] = cloned.statements.as_slice() else {
                panic!("expected a single function");
            };
            assert!(Arc::ptr_eq(&script.source, &source.text));
            assert_eq!(source.as_str(), "function f(名) { return 名; }");
        }
    }

    #[test]
    fn compiled_script_can_run_in_isolated_realms() {
        let limits = RuntimeLimits::default();
        let script = CompiledScript::compile(
            "var counter = typeof counter === 'undefined' ? 1 : counter + 1; counter;",
            &limits,
        )
        .expect("supported script should compile once");
        let mut first = parse_document("<!doctype html><p>first</p>");
        let mut second = parse_document("<!doctype html><p>second</p>");
        let mut first_runtime = JsRuntime::with_limits(&first.dom, limits);
        let mut second_runtime = JsRuntime::with_limits(&second.dom, limits);

        let first_value = first_runtime
            .execute_compiled(&mut first.dom, &script)
            .expect("first Realm executes")
            .value;
        let repeated_value = first_runtime
            .execute_compiled(&mut first.dom, &script)
            .expect("same Realm preserves globals")
            .value;
        let isolated_value = second_runtime
            .execute_compiled(&mut second.dom, &script)
            .expect("second Realm executes independently")
            .value;

        assert_eq!(first_value, super::JsValue::Number(1.0));
        assert_eq!(repeated_value, super::JsValue::Number(2.0));
        assert_eq!(isolated_value, super::JsValue::Number(1.0));
    }

    #[test]
    fn selector_class_list_and_dom_insertion_drive_the_shared_tree() {
        let mut parsed = parse_document(
            "<!doctype html><main id='app'><article class='card first'>one</article><article class='card'>two</article></main>",
        );
        let mut runtime = JsRuntime::new(&parsed.dom);

        runtime
            .execute(
                &mut parsed.dom,
                r##"
                    const root = document.querySelector("#app");
                    const cards = root.querySelectorAll("article.card");
                    cards[0].classList.add("selected", "visible");
                    cards[1].classList.toggle("card", false);
                    const badge = document.createElement("span");
                    badge.className = "badge";
                    badge.textContent = "ok";
                    root.insertBefore(badge, cards[0]);
                    const selected = root.querySelector(".selected");
                    const result = selected.classList.contains("visible") &&
                        selected.classList.item(0) === "card" &&
                        selected.classList.toString() === "card first selected visible" &&
                        root.querySelectorAll(".card").length === 1 &&
                        root.firstChild.className === "badge" &&
                        root.textContent === "okonetwo";
                "##,
            )
            .expect("selector and classList APIs should mutate the shared DOM");

        // `result` is a script lexical binding rather than a Window property.
        // Observe the same actual DOM result via its JavaScript identifier.
        assert_eq!(runtime.realm().global("result"), None);
        assert_eq!(
            runtime.execute(&mut parsed.dom, "result").unwrap().value,
            super::JsValue::Boolean(true)
        );
    }

    #[test]
    fn click_dispatches_listener_property_handler_and_bubbles() {
        let mut parsed =
            parse_document("<!doctype html><main id='app'><button id='go'>go</button></main>");
        let mut runtime = JsRuntime::new(&parsed.dom);

        runtime
            .execute(
                &mut parsed.dom,
                r##"
                    const app = document.querySelector("#app");
                    const button = document.querySelector("#go");
                    let log = "";
                    app.addEventListener("click", function(event) {
                        log = log + event.type + event.target.id + event.currentTarget.id;
                    });
                    button.addEventListener("click", function() { log = log + "listener"; });
                    button.onclick = function() { log = log + "property"; };
                    button.click();
                    const result = log;
                "##,
            )
            .expect("click should invoke listeners, onclick, and bubbling ancestors");

        // The listener result remains observable through its lexical binding
        // without being installed as a property on the Window object.
        assert_eq!(runtime.realm().global("result"), None);
        assert_eq!(
            runtime.execute(&mut parsed.dom, "result").unwrap().value,
            super::JsValue::String("listenerpropertyclickgoapp".into())
        );
    }

    #[test]
    fn declaration_lists_are_instantiated_without_internal_panics() {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);

        let global = runtime
            .execute(
                &mut parsed.dom,
                "let first = 1, second = 2; const third = 3, fourth = 4; first + second + third + fourth;",
            )
            .expect("global declaration lists should instantiate every lexical binding");
        assert_eq!(global.value, super::JsValue::Number(10.0));

        let block = runtime
            .execute(
                &mut parsed.dom,
                "{ let fifth = 5, sixth = 6; const seventh = 7, eighth = 8; fifth + sixth + seventh + eighth; }",
            )
            .expect("block declaration lists should instantiate every lexical binding");
        assert_eq!(block.value, super::JsValue::Number(26.0));
    }

    #[test]
    fn arrow_functions_support_expression_bodies_closures_and_lexical_this() {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let outcome = runtime
            .execute(
                &mut parsed.dom,
                r"
                    var addArrow = (left, right) => left + right;
                    var makeAdderArrow = base => value => base + value;
                    var holder = {
                        value: 40,
                        read: function() {
                            var arrow = () => this.value;
                            return arrow();
                        }
                    };
                    addArrow(1, 2) + makeAdderArrow(4)(5) + holder.read();
                ",
            )
            .expect("arrow functions should execute");
        assert_eq!(outcome.value, super::JsValue::Number(52.0));

        let error = runtime
            .execute(&mut parsed.dom, "new (() => 1); ")
            .expect_err("arrow functions are not constructors");
        assert_eq!(error.kind(), JsErrorKind::Type);
    }

    #[test]
    fn update_expressions_and_member_assignments_evaluate_references_once() {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let outcome = runtime
            .execute(
                &mut parsed.dom,
                r"
                    var calls = 0;
                    var item = { value: 4 };
                    function getItem() { calls += 1; return item; }
                    var postfix = getItem().value++;
                    var prefix = ++getItem().value;
                    getItem().value = calls;
                    postfix * 1000 + prefix * 100 + item.value * 10 + calls;
                ",
            )
            .expect("updates and assignments should execute");

        assert_eq!(outcome.value, super::JsValue::Number(4_633.0));
    }

    #[test]
    fn execution_step_limit_is_reported() {
        let mut parsed = parse_document("<!doctype html><p id='x'>x</p>");
        let limits = RuntimeLimits {
            max_execution_steps: 2,
            ..RuntimeLimits::default()
        };
        let mut runtime = JsRuntime::with_limits(&parsed.dom, limits);
        let error = runtime
            .execute(&mut parsed.dom, "document.getElementById('x');")
            .expect_err("small execution budget should stop traversal");
        assert_eq!(error.kind(), JsErrorKind::ResourceLimit);
    }
}
