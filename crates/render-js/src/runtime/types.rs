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

use render_dom::NodeId;

use crate::JsValue;
use crate::ObjectId;
use crate::RealmId;
use crate::fast_hash::StringHasher;
use crate::parser::Expr;
use crate::parser::FunctionKind;
use crate::parser::SourceSpan;
use crate::parser::Statement;
use crate::parser::VariableKind;
use crate::runtime::builtins::promise::PromiseState;
use crate::value::canonical_index;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::rc::Rc;

/// One environment binding name, shared by the function metadata, activation
/// plan and every call environment that binds it. Looking up a `&str` works
/// through `Borrow<str>`, and inserting a precomputed parameter, local or
/// `"this"` is a refcount bump instead of a fresh String allocation.
pub(super) type BindingKey = Rc<str>;

pub(super) type BindingMap = HashMap<BindingKey, Binding, BuildHasherDefault<StringHasher>>;

/// Global declaration bindings use the same cheap string hash as function
/// parameters and locals; every top-level identifier read checks this map.
pub(super) type GlobalBindingMap = HashMap<String, GlobalBinding, BuildHasherDefault<StringHasher>>;

#[derive(Clone, Debug)]
pub(super) struct Binding {
    pub(super) value: JsValue,
    pub(super) mutable: bool,
    pub(super) initialized: bool,
    pub(super) kind: VariableKind,
}

/// A script global environment has two distinct records (ECMA-262 9.1.1.4).
/// Var names refer to properties of the actual global object. Lexical names
/// hold independent values even if Window already has a property of that name.
#[derive(Clone, Debug)]
pub(super) enum GlobalBinding {
    Var,
    Lexical(Binding),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ObjectEntryKind {
    Keys,
    Values,
    Entries,
}

/// A value a `using` or `await using` binding declared, held until the scope
/// that declared it is left (ECMA-262 `[[DisposableResourceStack]]`).
#[derive(Clone, Debug)]
pub(super) struct ScopeResource {
    pub(super) resource: crate::value::DisposeResource,
    /// `await using`: the disposal result is awaited.
    pub(super) is_async: bool,
}

#[derive(Debug, Default)]
pub(crate) struct EnvironmentRecord {
    pub(super) bindings: BindingMap,
    pub(super) function_scope: bool,
    /// The name of a `catch` clause's simple (identifier) parameter. Annex B.3.4
    /// lets eval code `var`-declare that name, so the record does not conflict.
    pub(super) simple_catch_parameter: Option<String>,
    /// The bindings eval code created in this record, which `delete` may remove:
    /// ECMA-262 19.2.1.2 creates them with `CreateMutableBinding(name, true)`.
    pub(super) deletable: BTreeSet<String>,
    /// Set while a call binds its parameters, whose expressions may run eval code.
    /// Eval code there may not `var`-declare a name this record binds, such as a
    /// parameter or the implicit `arguments` (ECMA-262 10.2.11).
    pub(super) parameter_scope: bool,
    /// Live import bindings of a module environment; empty elsewhere.
    pub(super) imports: BTreeMap<String, super::module::ImportRef>,
    /// The key of the module this record is the environment of; `None` elsewhere.
    /// Dynamic `import()` in code of the module resolves against it.
    pub(super) module: Option<String>,
    /// The binding object of a `with` statement's object environment record
    /// (ECMA-262 9.1.1.2). Its properties are bindings, consulted before the
    /// records outside the `with` body.
    pub(super) with_object: Option<ObjectId>,
    /// Resources declared by `using` bindings of this scope, in declaration
    /// order. Disposal pops them, so a resource is disposed once.
    pub(super) disposables: Vec<ScopeResource>,
}

pub(crate) type Environment = Rc<RefCell<EnvironmentRecord>>;

/// What a read of one binding of an environment finds.
pub(crate) enum BindingRead {
    /// The record has no binding of that name.
    Absent,
    /// The binding exists but is still in its temporal dead zone.
    Uninitialized,
    Value(crate::JsValue),
}

impl EnvironmentRecord {
    /// The state of binding `name` of this record.
    pub(crate) fn binding_value(&self, name: &str) -> BindingRead {
        match self.bindings.get(name) {
            None => BindingRead::Absent,
            Some(binding) if binding.initialized => BindingRead::Value(binding.value.clone()),
            Some(_) => BindingRead::Uninitialized,
        }
    }
}

/// The per-function parameter-to-index map shared by every mapped arguments
/// object the function creates. The old per-call `BTreeMap<String, String>`
/// allocated a tree node, index strings and name strings on every call;
/// parameter names never change, so the mapping is computed once.
#[derive(Debug)]
pub(crate) struct ArgumentsPlan {
    names: Rc<[BindingKey]>,
    /// Whether the parameter at this index is the last parameter with its
    /// name, and therefore maps its argument index to its binding.
    mapped: Box<[bool]>,
}

impl ArgumentsPlan {
    pub(super) fn new(names: Rc<[BindingKey]>) -> Rc<Self> {
        let mut mapped = vec![true; names.len()];
        for index in 0..names.len() {
            if names[index + 1..]
                .iter()
                .any(|later| later == &names[index])
            {
                mapped[index] = false;
            }
        }
        Rc::new(Self {
            names,
            mapped: mapped.into_boxed_slice(),
        })
    }
}

/// The `[[ParameterMap]]` of a mapped arguments object (ECMA-262 10.4.4). Each
/// index that is still mapped reads and writes the binding of its parameter in
/// the call's environment record, so the object and the parameter stay in step.
#[derive(Clone)]
pub(crate) struct ArgumentsMap {
    environment: Environment,
    plan: Rc<ArgumentsPlan>,
    /// Only argument indices below this count were passed, and thus mapped.
    mapped_count: usize,
    /// Indices whose mapping a define/delete operation removed. Empty in
    /// normal code, so cloning the host copies no allocation.
    removed: Vec<u32>,
}

impl ArgumentsMap {
    pub(crate) fn new(
        environment: Environment,
        plan: Rc<ArgumentsPlan>,
        argument_count: usize,
    ) -> Self {
        let mapped_count = argument_count.min(plan.names.len());
        Self {
            environment,
            plan,
            mapped_count,
            removed: Vec::new(),
        }
    }

    /// The parameter binding that property key maps to, if any. Only canonical
    /// argument indices below the passed-argument count can map.
    fn mapped_parameter(&self, key: &str) -> Option<&BindingKey> {
        let index = canonical_index(key)? as usize;
        if index >= self.mapped_count || !self.plan.mapped[index] {
            return None;
        }
        if !self.removed.is_empty()
            && let Ok(index) = u32::try_from(index)
            && self.removed.contains(&index)
        {
            return None;
        }
        Some(&self.plan.names[index])
    }

    /// The parameter record that the mapped indices read and write.
    pub(crate) fn environment(&self) -> &Environment {
        &self.environment
    }

    /// Whether the index `key` is still linked to its parameter.
    pub(crate) fn is_mapped(&self, key: &str) -> bool {
        self.mapped_parameter(key).is_some()
    }

    /// The value of the parameter that the mapped index `key` is linked to,
    /// which the arguments object's `[[GetOwnProperty]]` and `[[Get]]` report,
    /// or `None` when `key` is not mapped.
    pub(crate) fn mapped_value(&self, key: &str) -> Option<JsValue> {
        let name: &str = self.mapped_parameter(key)?;
        match self.environment.borrow().binding_value(name) {
            BindingRead::Value(value) => Some(value),
            BindingRead::Absent | BindingRead::Uninitialized => None,
        }
    }

    /// Writes `value` to the parameter that the mapped index `key` is linked to,
    /// as the arguments object's `[[Set]]` and `[[DefineOwnProperty]]` do. Does
    /// nothing when `key` is not mapped.
    pub(crate) fn store(&self, key: &str, value: &JsValue) {
        let Some(name) = self.mapped_parameter(key) else {
            return;
        };
        let name: &str = name;
        if let Some(binding) = self.environment.borrow_mut().bindings.get_mut(name) {
            binding.value = value.clone();
        }
    }

    /// Removes the link of `key`, as the arguments object's `[[DefineOwnProperty]]`
    /// and `[[Delete]]` do: the index is an ordinary property from now on.
    pub(crate) fn unmap(&mut self, key: &str) {
        if self.mapped_parameter(key).is_none() {
            return;
        }
        if let Some(index) = canonical_index(key)
            && !self.removed.contains(&index)
        {
            self.removed.push(index);
        }
    }
}

impl PartialEq for ArgumentsMap {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.environment, &other.environment)
            && Rc::ptr_eq(&self.plan, &other.plan)
            && self.mapped_count == other.mapped_count
            && self.removed == other.removed
    }
}

impl std::fmt::Debug for ArgumentsMap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ArgumentsMap")
            .field("names", &self.plan.names)
            .field("mapped_count", &self.mapped_count)
            .field("removed", &self.removed)
            .finish_non_exhaustive()
    }
}

/// Upper bound on buffered `console.*` messages; the oldest entry is dropped
/// when script logs past it so a chatty page cannot exhaust memory.
pub(super) const MAX_BUFFERED_CONSOLE_MESSAGES: usize = 4096;

/// The distinct registration algorithms: addEventListener stores a callback,
/// while a Window load event handler has stable order and a replaceable value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ListenerKind {
    Regular,
    WindowLoadHandler,
}

pub(super) type ListenerMap = std::collections::BTreeMap<String, Vec<Listener>>;

/// One registration in the event listener list (DOM Standard §2.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Listener {
    /// Removing and re-adding the same callback creates a new registration,
    /// invisible to an active invocation.
    pub(super) id: u64,
    pub(super) signal: Option<ObjectId>,
    /// A function, or an object whose `handleEvent` method is called.
    pub(super) callback: ObjectId,
    pub(super) capture: bool,
    pub(super) once: bool,
    pub(super) passive: bool,
    /// The distinct Window.onload event-handler registration. Its callback
    /// field is a unique identity, while the current Window property is called.
    pub(super) kind: ListenerKind,
}

/// One stop on an event's path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    Node(render_dom::NodeId),
    /// The window of a realm.
    Window(crate::RealmId),
    /// An `EventTarget` without a DOM parent.
    Object(ObjectId),
}

/// One step of an event's path (DOM §2.9), with what a script reads at it.
#[derive(Clone, Copy, Debug)]
pub(super) struct PathEntry {
    /// Where the step's listeners are registered.
    pub(super) stop: Stop,
    /// The object `currentTarget` is at this step.
    pub(super) object: ObjectId,
    /// The object `target` is at this step: retargeted through shadow roots.
    pub(super) target: ObjectId,
    /// The object `relatedTarget` is at this step, when the event has one.
    pub(super) related: Option<ObjectId>,
    /// Whether the step's listeners run in the `AT_TARGET` phase.
    pub(super) at_target: bool,
    /// Whether the step is a closed shadow root, which `composedPath()` hides
    /// from listeners outside it.
    pub(super) root_of_closed_tree: bool,
    /// Snapshot taken before dispatch, so reparenting during listeners does
    /// not change whether DOM's legacy Window.event is assigned at this step.
    pub(super) invocation_target_in_shadow_tree: bool,
}

/// Dispatch state that belongs to an `Event` while it is being dispatched.
/// The canceled and stop-propagation flags persist on the event object
/// itself (`ObjectHost::Event`), because the spec lets them be set outside a
/// dispatch.
#[derive(Clone, Debug, Default)]
pub(super) struct EventFlags {
    pub(super) stop_immediate: bool,
    /// Set while a passive listener runs, where `preventDefault` is ignored.
    pub(super) in_passive_listener: bool,
    /// The event's path, which `composedPath()` reads from.
    pub(super) path: Vec<PathEntry>,
    /// The index in `path` of the step whose listeners are running.
    pub(super) current: usize,
    /// The event is an `ErrorEvent` raised by an uncaught error, so the window's
    /// `onerror` handler is called with the five error arguments.
    pub(super) error_event: bool,
}

/// How a user function is created, beyond its name, parameters and body.
pub(super) struct FunctionFlags {
    /// Arrow functions bind no `this` of their own.
    pub(super) arrow: bool,
    /// Class code runs in strict mode.
    pub(super) strict: bool,
    pub(super) class: Option<Rc<ClassFunction>>,
    pub(super) kind: FunctionKind,
    /// An object-literal method or accessor. Unlike a plain sloppy function, it has
    /// no own `caller` or `arguments` (ECMA-262 15.4).
    pub(super) method: bool,
}

#[derive(Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent fact about the function's code"
)]
pub(super) struct UserFunction {
    pub(super) name: Option<String>,
    /// Parameter binding names, shared with the arguments plan and every call
    /// environment so binding a parameter never allocates a String key.
    pub(super) parameters: Rc<[BindingKey]>,
    /// Maps positional argument indices to parameter bindings for the mapped
    /// arguments object this function creates.
    pub(super) arguments_plan: Rc<ArgumentsPlan>,
    /// Default initializer expressions parallel to `parameters`; `None` for
    /// parameters without one. A default evaluates left to right whenever
    /// its argument is `undefined` or absent, in the call environment built
    /// so far, so later defaults see earlier bindings.
    pub(super) defaults: Vec<Option<Expr>>,
    /// The `var` declaration that binds a destructuring parameter, parallel to
    /// `parameters`; `None` for a plain parameter. [`JsRuntime::bind_parameters`]
    /// runs it during the call, before any body statement.
    pub(super) patterns: Vec<Option<Statement>>,
    pub(super) body: crate::parser::FunctionBody,
    /// The scope chain the function closed over, captured when it was created.
    /// Shared between the function's metadata and every call, which only needs
    /// to prepend its own call environment to it.
    pub(super) captured_environment: Rc<[Environment]>,
    /// Only arrows inherit the surrounding constructor's new.target.
    pub(super) lexical_new_target: Option<ObjectId>,
    /// Arrow functions do not bind their own `this`; they resolve the
    /// enclosing function's `this` binding lexically.
    pub(super) arrow: bool,
    /// Class methods and constructors run in strict mode: a nullish `this`
    /// never falls back to the global object.
    pub(super) strict: bool,
    /// Class-specific metadata for methods and constructors; `None` for
    /// ordinary functions.
    pub(super) class: Option<Rc<ClassFunction>>,
    /// The private-name scope lexically enclosing the function, captured when
    /// it is created, so a call resolves `#name` where the code was written
    /// rather than where it is called from.
    pub(super) private_scope: Option<Rc<PrivateScope>>,
    /// The final parameter collects the remaining arguments into an array.
    pub(super) rest: bool,
    /// A parameter list with no rest element, default initializer or pattern.
    /// Calls take the direct positional-binding path when this is true.
    pub(super) simple_parameters: bool,
    /// At least one parameter has a default initializer, so the call creates
    /// the whole parameter list uninitialized before evaluating any default.
    pub(super) has_defaults: bool,
    /// The body declares a `using` resource, so leaving the call disposes it.
    pub(super) has_disposables: bool,
    /// Whether calling the function starts a generator or an async activation.
    pub(super) kind: FunctionKind,
    /// Whether the body can reach the arguments object (see
    /// `parser::body_observes_arguments`). A call builds the object only then:
    /// nothing else can name it, so an unobserved object is never visible.
    pub(super) uses_arguments: bool,
    /// The function context an arrow inherits from the code it was created in.
    /// Other functions derive theirs from their own metadata at each call.
    pub(super) this_context: ThisContext,
    /// The function's own source text, which `Function.prototype.toString`
    /// returns. `None` for a function the parser did not spell out.
    pub(super) source: Option<SourceSpan>,
    /// The script URL this function was created by, for stack traces.
    pub(super) source_name: Option<String>,
    /// `FunctionDeclarationInstantiation` data for the body, computed once
    /// when the function is created. A call then creates the same bindings
    /// without re-scanning the body and rebuilding its declaration maps.
    /// `None` when the body has a declaration error: the call path re-scans it
    /// so the error is still reported as a `SyntaxError` at call time.
    pub(super) activation: Option<ActivationPlan>,
    /// Lazily compiled safe scalar bytecode. Keep only a pointer-sized cache
    /// in every function record: a fallback function stores None and never
    /// allocates a Program. The immutable compiled scalar frame has no GC roots.
    pub(super) numeric_vm: std::cell::OnceCell<Option<Box<super::numeric_vm::Program>>>,
}

/// Precomputed hoisting information for one function body (ECMA-262 10.2.11).
#[derive(Clone, Debug, Default)]
pub(super) struct ActivationPlan {
    /// Lexical declarations in sorted-name order, the order the records are
    /// created in.
    pub(super) lexical: Vec<(BindingKey, VariableKind)>,
    /// `var` names plus Annex B block-function names, sorted.
    pub(super) vars: Vec<BindingKey>,
    /// Indices into `UserFunction::body` of hoisted function declarations, in
    /// source order. The declarations are instantiated from the body itself,
    /// so the plan does not copy their parameter lists or nested bodies.
    pub(super) functions: Vec<usize>,
    /// Local bindings that no nested code can read or write once the call
    /// returns. Only computed for a call whose environment actually escapes.
    pub(super) dead_after_return: std::cell::OnceCell<Box<[BindingKey]>>,
}

/// The function context that `this` and the other per-function bindings come
/// from: the nearest non-arrow function, class field initializer or static
/// block (ECMA-262 19.2.1.1 steps 5 to 7). A direct eval inherits it, which
/// decides the `new.target`, `super` and `arguments` its code may use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent early-error context of the eval code"
)]
pub(super) struct ThisContext {
    /// `inFunction`: the code is in a function, so `new.target` is allowed.
    pub(super) function: bool,
    /// `inMethod`: `super.name` is allowed.
    pub(super) method: bool,
    /// `inDerivedConstructor`: `super()` is allowed.
    pub(super) derived_constructor: bool,
    /// `inClassFieldInitializer`: `arguments` is not allowed.
    pub(super) class_field_initializer: bool,
}

/// One class body's private-name registry, chained to the lexically
/// enclosing class so a nested class can access outer private names.
#[derive(Clone, Debug, Default)]
pub(super) struct PrivateScope {
    pub(super) names: BTreeMap<String, u64>,
    pub(super) outer: Option<Rc<PrivateScope>>,
}

impl PrivateScope {
    /// Resolve a written private name through the lexical class chain.
    pub(super) fn resolve(&self, name: &str) -> Option<u64> {
        let mut scope = self;
        loop {
            if let Some(id) = scope.names.get(name) {
                return Some(*id);
            }
            scope = scope.outer.as_deref()?;
        }
    }

    /// Every private name visible from this scope, through the lexical chain.
    pub(super) fn visible_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut scope = Some(self);
        while let Some(current) = scope {
            names.extend(current.names.keys().cloned());
            scope = current.outer.as_deref();
        }
        names
    }
}

/// Class-specific metadata carried by a method or constructor function.
#[derive(Clone, Debug, Default)]
pub(super) struct ClassFunction {
    /// The object `super.property` starts from (the class prototype for
    /// instance methods, the constructor for static methods).
    pub(super) home_object: Option<ObjectId>,
    /// The actual class constructor, used to observe its live [[Prototype]]
    /// for both implicit and explicit derived construction.
    pub(super) constructor_object: Option<ObjectId>,
    /// A synthesized derived constructor forwards its argument list directly.
    pub(super) default_derived: bool,
    pub(super) derived: bool,
    /// Instance fields initialized by a constructor (base) or by its
    /// `super()` call (derived).
    pub(super) fields: Vec<ClassFieldDefinition>,
    /// Class-body private-name registry: written name -> unique id.
    pub(super) private_names: Rc<PrivateScope>,
    /// Whether this function is a constructor at all (base constructors are
    /// constructible; methods are not).
    pub(super) constructor: bool,
    /// Environment vector of the class body, used to evaluate field
    /// initializers when `super()` completes.
    pub(super) environment: Vec<Environment>,
}

/// One class field definition: its resolved key and optional initializer.
#[derive(Clone, Debug)]
pub(super) struct ClassFieldDefinition {
    pub(super) key: ClassFieldKey,
    pub(super) initializer: Option<crate::parser::Expr>,
}

#[derive(Clone, Debug)]
pub(super) enum ClassFieldKey {
    Named(String),
    Symbol(crate::JsSymbol),
    /// The private name's id, and its written name for function naming.
    Private(u64, String),
    /// A compiler-reserved backing field and the declared accessor's name.
    AutoAccessor(u64, String),
}

/// Per-call class context backing `super`, `new.target`, private names, and
/// instance-field initialization. Pushed by every user-function call; arrows
/// inherit the frame of the function they execute inside.
#[derive(Clone, Debug, Default)]
pub(super) struct ClassFrame {
    pub(super) function: Option<Rc<ClassFunction>>,
    /// Lexical private scope for `#name` resolution; set while class bodies,
    /// field initializers, and static blocks evaluate, even outside a call.
    pub(super) private_scope: Option<Rc<PrivateScope>>,
    /// The function context of the code this frame runs; see [`ThisContext`].
    pub(super) this_context: ThisContext,
    /// Whether the code this frame runs is strict mode code. Writes to
    /// immutable bindings and undeclared names depend on it.
    pub(super) strict: bool,
}

/// One active JavaScript call frame, retained for stack traces and
/// depth-limit diagnostics. The label is kept symbolic so an ordinary call
/// does not format or allocate a string; it is materialized only when a trace
/// is actually rendered (an error, `Error.stack`, or a diagnostic).
#[derive(Clone, Debug)]
pub(super) enum CallFrame {
    /// A running user function: the index of its code in `JsRuntime::functions`.
    Function(usize),
    /// A running generator or async activation, whose name was fixed when it
    /// was created.
    Label(Rc<str>),
    /// A native builtin; its frame name is the variant's `Debug` form.
    Native(crate::value::NativeFunction),
}

/// Where the outcome of a promise reaction is delivered (ECMA-262 27.2.1.1).
///
/// `Record` is an intrinsic promise settled directly; its wrapper object is kept
/// so the collector reaches the record through the object graph. `Functions`
/// is the resolve and reject pair a constructor's executor captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromiseCapability {
    Record { promise: usize, object: ObjectId },
    Functions { resolve: ObjectId, reject: ObjectId },
}

impl JsMicrotask {
    /// MSE append/event algorithms run on the media task source rather than
    /// the current JavaScript microtask checkpoint.
    #[must_use]
    pub const fn is_media_source_task(&self) -> bool {
        matches!(
            self,
            Self::MediaSourceEvent(_, _)
                | Self::MediaSourceAppend(_)
                | Self::MediaSourceVideoEvent(_, _, _)
                | Self::MediaSourcePlaying(_, _)
        )
    }

    /// The objects this task keeps reachable while it is queued or running.
    /// A batch queued outside the runtime (the embedding's event loop) must be
    /// registered with [`JsRuntime::set_external_microtask_roots`], because the
    /// collector cannot see the embedding's container.
    pub(super) fn collect_object_roots(&self, roots: &mut Vec<ObjectId>) {
        match self {
            Self::ObjectEvent(object, _)
            | Self::MediaSourceVideoEvent(object, _, _)
            | Self::MediaSourcePlaying(object, _)
            | Self::MediaSourceEvent(object, _)
            | Self::MediaSourceAppend(object)
            | Self::Callback(object)
            | Self::IntersectionObserver(object)
            | Self::ResizeObserver(object)
            | Self::MutationObserver(object)
            | Self::MediaQueryListChange(object) => roots.push(*object),
            Self::PromiseReaction {
                handler,
                argument,
                capability,
                ..
            } => {
                if let Some(handler) = handler {
                    roots.push(*handler);
                }
                if let JsValue::Object(object) = argument {
                    roots.push(*object);
                }
                match capability {
                    Some(PromiseCapability::Record { object, .. }) => roots.push(*object),
                    Some(PromiseCapability::Functions { resolve, reject }) => {
                        roots.push(*resolve);
                        roots.push(*reject);
                    }
                    None => {}
                }
            }
            Self::DialogClosed(_) | Self::MediaElementEvent(_, _) => {}
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct PromiseReaction {
    pub(super) on_fulfilled: Option<ObjectId>,
    pub(super) on_rejected: Option<ObjectId>,
    pub(super) capability: Option<PromiseCapability>,
}

#[derive(Clone, Debug)]
pub(super) struct PromiseRecord {
    pub(super) state: PromiseState,
    pub(super) reactions: Vec<PromiseReaction>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JsMicrotask {
    Callback(ObjectId),
    /// Fire the `close` event at a dialog (HTML §4.11.2): `close()` and
    /// `requestClose()` remove the `open` attribute synchronously but queue
    /// the event, and this is the queue.
    DialogClosed(NodeId),
    /// Non-bubbling trusted DOM media lifecycle event.
    MediaElementEvent(NodeId, String),
    /// Resolve listeners at delivery time so a queued event cannot revive
    /// a registration removed by `abort()` or `removeEventListener()`.
    ObjectEvent(ObjectId, String),
    MediaSourceEvent(ObjectId, String),
    MediaSourceAppend(ObjectId),
    MediaSourceVideoEvent(ObjectId, u64, String),
    MediaSourcePlaying(ObjectId, u64),
    IntersectionObserver(ObjectId),
    ResizeObserver(ObjectId),
    MutationObserver(ObjectId),
    /// A `MediaQueryList` whose `matches` flipped, so its `change` listeners
    /// have to run. Not an observer and not a callback: the invocation is a
    /// dispatch to whichever of `onchange`, `change` listeners and the deprecated
    /// `addListener` callbacks are present, and the embedding owns the choice of
    /// when in the frame that happens.
    MediaQueryListChange(ObjectId),
    PromiseReaction {
        handler: Option<ObjectId>,
        argument: JsValue,
        fulfilled: bool,
        capability: Option<PromiseCapability>,
    },
}

/// The scheduling flavor of a timer registered from script.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimerKind {
    /// `setTimeout`: fires once.
    Timeout,
    /// `setInterval`: the embedding re-arms it after each fire.
    Interval,
    /// `requestAnimationFrame`: fires once per frame the embedding drives.
    AnimationFrame,
}

/// An `Atomics.waitAsync` waiter (ECMA-262 25.4.3.14 `AddWaiter`): the location it
/// waits on, the promise its caller holds, and the timeout the embedding fires for
/// it when the wait is finite. A waiter is removed when it is notified or times out.
#[derive(Debug)]
pub(super) struct AtomicsWaiter {
    /// Identifies the waiter in the arguments of its timeout.
    pub(super) id: u64,
    /// The registered cross-agent waiter; dropping it unregisters it.
    pub(super) shared_waiter: crate::shared_memory::SharedWaiter,
    /// The promise record the result settles, and the object that wraps it.
    pub(super) promise: usize,
    pub(super) promise_object: ObjectId,
    /// The timer that times the wait out, while it is still scheduled.
    pub(super) timer: Option<u64>,
    /// A timeout longer than one host timer must re-arm instead of expiring early.
    pub(super) timer_recheck: bool,
}

/// The `document.readyState` of the page that owns a runtime (HTML 3.1.3). A new
/// document is `loading`; the embedding moves it to `interactive` when its
/// parser-blocking scripts have run and to `complete` once its resources settle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentReadyState {
    Loading,
    Interactive,
    Complete,
}

impl DocumentReadyState {
    /// The value `document.readyState` reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Loading => "loading",
            Self::Interactive => "interactive",
            Self::Complete => "complete",
        }
    }
}

/// What a timer runs when it fires.
#[derive(Clone, Debug)]
pub enum TimerHandler {
    /// A callable: the `Function` form of `setTimeout` or `setInterval`, a
    /// `requestAnimationFrame` callback, or an engine-internal native callback.
    Callback(ObjectId),
    /// The string form. HTML 8.6 (timer initialization steps) runs the string as
    /// a classic script in the global scope when the timer fires. A compile or
    /// runtime failure is reported as an uncaught exception, like any script's.
    Script(String),
}

/// A handler registered through the global timer functions. The runtime retains
/// only callable identities and script text; actual scheduling belongs to the
/// embedding page, which drains [`JsRuntime::take_pending_timer_requests`].
#[derive(Clone, Debug)]
pub struct TimerEntry {
    pub kind: TimerKind,
    pub handler: TimerHandler,
    pub delay_ms: f64,
    /// Extra arguments given to `setTimeout` or `setInterval` after the delay,
    /// passed to the callback on every run.
    pub arguments: Vec<JsValue>,
    /// The realm the timer was registered in. A timer owned by a worker or an
    /// iframe runs there, not in whichever realm happened to be current when
    /// the embedding fired it.
    pub realm: RealmId,
}

/// A scheduling request emitted while script executed. `Schedule` entries must
/// become event-loop tasks after the current execution; `Cancel` entries drop
/// previously scheduled tasks that have not fired yet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimerRequest {
    Schedule { id: u64, delay_ms: f64 },
    Cancel { id: u64 },
}

/// A navigation a script requested through the `Location` interface
/// (`location.assign`, `location.replace`, or a `location.href` write).
///
/// The runtime never loads URLs itself; the embedding drains these requests
/// and performs the actual navigation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigationRequest {
    pub url: String,
    /// `true` for `location.replace()`-style navigation that must not add a
    /// history entry.
    pub replace: bool,
}

/// A scroll position a script requested through `window.scrollTo`/`scrollBy`,
/// `window.scroll`, or `element.scrollIntoView()`.
///
/// The coordinates are absolute document-space CSS pixels and never negative.
/// The embedding owns clamping to the document's scroll range and repainting;
/// the runtime updates its own viewport snapshot at once so script reads see
/// the requested position in the same turn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollRequest {
    pub x: f64,
    pub y: f64,
}

/// A form submission a script requested through `form.submit()` or
/// `form.requestSubmit()`.
///
/// The runtime records the form and optional submitter; URL resolution, field
/// collection and encoding stay in the embedding, which already owns those
/// rules for user-initiated submissions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormSubmissionRequest {
    pub form: NodeId,
    /// The submit button named by `requestSubmit()`, or `None` for
    /// `form.submit()` and an omitted argument.
    pub submitter: Option<NodeId>,
}

/// A session-history change a script requested through the `History` interface.
/// The runtime records these and never applies them: the embedding updates its
/// session history, and performs any traversal itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryRequest {
    /// `history.pushState`: add an entry for `url` carrying `state`, the
    /// JSON text of the state value (`None` when it is `undefined`).
    Push { url: String, state: Option<String> },
    /// `history.replaceState`: replace the current entry's URL and state.
    Replace { url: String, state: Option<String> },
    /// `history.back()`, `history.forward()` and `history.go(delta)`.
    Go { delta: isize },
}

/// One network transfer (`fetch()` or `XMLHttpRequest`) that script queued.
///
/// The runtime never performs I/O; the embedding drains these requests
/// through [`JsRuntime::take_pending_fetch_requests`], executes them on its
/// transport, and completes each one by id through
/// [`JsRuntime::settle_fetch`].
/// The fetch/XHR credentials mode for one request. `SameOrigin` is the
/// default for both APIs: cookies go to same-origin targets only. XHR's
/// `withCredentials = true` and fetch's `credentials: "include"` select
/// `Include`, which also sends and stores cookies on cross-origin exchanges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FetchCredentials {
    #[default]
    SameOrigin,
    Include,
    Omit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingFetch {
    /// Correlation id echoed back to [`JsRuntime::settle_fetch`]. Ids are
    /// unique per runtime and never reused.
    pub id: u64,
    /// Absolute request URL, already resolved against the document base.
    pub url: String,
    /// Uppercased request method (`GET`, `POST`, ...).
    pub method: String,
    /// Caller-provided request headers in submission order.
    pub headers: Vec<(String, String)>,
    /// Request body for methods that carry one.
    pub body: Option<String>,
    /// Whether the browser may attach and store cookies on this exchange.
    pub credentials: FetchCredentials,
}

/// Completed transfer handed back through [`JsRuntime::settle_fetch`].
///
/// HTTP 4xx/5xx responses are successful transfers (matching the `fetch`
/// contract); the `Err` side of `settle_fetch` is reserved for transport
/// failures such as DNS, TLS, timeout, or cancellation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchOutcome {
    /// Numeric HTTP status code, including non-success statuses.
    pub status: u16,
    /// Reason phrase exactly as received (may be empty).
    pub status_text: String,
    /// Response headers in wire order.
    pub headers: Vec<(String, String)>,
    /// Raw response body bytes.
    pub body: Vec<u8>,
}

/// A compiled regular expression. `lastIndex` is an ordinary own property of
/// the `RegExp` object, not state kept here.
#[derive(Debug)]
pub(super) struct RegexRecord {
    pub(super) compiled: std::rc::Rc<crate::regex::Compiled>,
    /// `[[LegacyFeaturesEnabled]]` (Annex B.2.4): set when the instance is made by
    /// `%RegExp%` itself, so `compile` is available only to such instances.
    pub(super) legacy: bool,
}

/// Severity of a buffered `console.*` message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsoleLevel {
    Debug,
    Error,
    Info,
    Log,
    Warn,
}

impl ConsoleLevel {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Error => "error",
            Self::Info => "info",
            Self::Log => "log",
            Self::Warn => "warn",
        }
    }
}

/// One buffered console message drained by the embedding.
#[derive(Clone, Debug)]
pub struct ConsoleMessage {
    pub level: ConsoleLevel,
    pub text: String,
}

/// Border-box geometry of one element in CSS pixels, captured from the latest
/// layout pass and installed into the runtime by the embedding. Values are
/// stale by at most one render turn; elements without boxes read as zero.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct ElementRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Accepted positive physical nested scrolling offsets, keyed by stable DOM node.
pub type ElementScrollOffsets = BTreeMap<NodeId, (f32, f32)>;

/// Used layout metrics in CSS pixels. A border box, visible padding box,
/// and scrolling area are different CSSOM View concepts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ElementMetrics {
    /// Bounding union of non-empty border boxes, or the first box when all
    /// are empty. Extra fragment storage is allocated only for split boxes.
    pub border: ElementRect,
    pub fragmented_borders: Option<Vec<ElementRect>>,
    /// Non-replaced inline boxes have CSSOM border fragments but no client
    /// area and do not participate in `ResizeObserver` size observations.
    pub non_replaced_inline: bool,
    pub client_width: f32,
    pub client_height: f32,
    pub client_left: f32,
    pub client_top: f32,
    pub scroll_width: f32,
    pub scroll_height: f32,
    /// CSSOM and wheel bounds; hidden accepts only programmatic scrolling.
    pub programmatic_scroll_max: (f32, f32),
    pub wheel_scroll_max: (f32, f32),
    /// Viewport-relative intersection of nested rectangular overflow clips, when projected.
    pub hit_clip: Option<ElementRect>,
}

impl ElementMetrics {
    /// Add another real border box of this same element. Anonymous/generated
    /// content has no DOM source and is not attributed to its host.
    pub fn add_border_fragment(&mut self, rect: ElementRect) {
        self.fragmented_borders
            .get_or_insert_with(|| vec![self.border])
            .push(rect);
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        if self.border.width <= 0.0 || self.border.height <= 0.0 {
            self.border = rect;
            return;
        }
        let x = self.border.x.min(rect.x);
        let y = self.border.y.min(rect.y);
        let right = (self.border.x + self.border.width).max(rect.x + rect.width);
        let bottom = (self.border.y + self.border.height).max(rect.y + rect.height);
        self.border = ElementRect {
            x,
            y,
            width: right - x,
            height: bottom - y,
        };
    }
}

/// A scroll-dependent CSSOM projection of affected element border fragments.
/// The embedding owns the immutable layout metadata and exact paint placement.
pub trait ViewportGeometryProjection: std::fmt::Debug + Send + Sync {
    fn project(&self, viewport: ElementRect) -> BTreeMap<u64, ElementMetrics>;
    fn project_with_scroll(
        &self,
        viewport: ElementRect,
        _offsets: &ElementScrollOffsets,
    ) -> BTreeMap<u64, ElementMetrics> {
        self.project(viewport)
    }
}

/// Geometry and computed styles from one fresh style+layout revision.
#[derive(Clone, Debug, Default)]
pub struct GeometrySnapshot {
    pub metrics: BTreeMap<u64, ElementMetrics>,
    pub projection: Option<std::sync::Arc<dyn ViewportGeometryProjection>>,
    pub styles: BTreeMap<NodeId, render_css::computed::ComputedStyle>,
}

/// The embedding resolves geometry with the same layout engine used for paint.
/// The runtime invokes this only when a geometry read sees a dirty revision.
/// Keeping it a host boundary also leaves standalone ECMAScript runtimes free
/// of layout, fonts and browser resource state.
pub trait GeometryHost: std::fmt::Debug {
    /// Resolve computed CSS values without final layout when the embedding
    /// has that path. Older embedders can return None and use their layout
    /// snapshot as the conservative fallback.
    fn styles(
        &mut self,
        _dom: &render_dom::Dom,
        _viewport: ElementRect,
        _device_pixel_ratio: f64,
    ) -> Option<BTreeMap<NodeId, render_css::computed::ComputedStyle>> {
        None
    }

    fn layout(
        &mut self,
        dom: &render_dom::Dom,
        viewport: ElementRect,
        device_pixel_ratio: f64,
    ) -> GeometrySnapshot;
}
