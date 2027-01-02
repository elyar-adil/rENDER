//! Running compiled coroutines: generators and async functions.
//!
//! [`super::coroutine`] turns a function body into instructions; this module
//! executes them with an explicit program counter, a stack of enclosing loops
//! and a stack of `try` handlers, so a body can stop at a `yield` or `await`
//! and be continued from the same place later.
//!
//! Everything a collector needs to see lives in ordinary environment bindings
//! with names a script cannot write (`%t…` temporaries, `%i…` iterators,
//! `%p…` pending `finally` completions). A suspended coroutine therefore
//! keeps its values alive simply by keeping its scope chain alive.

use super::JsRuntime;
use super::builtins::object::PropertyName;
use super::class::PreparedClass;
use super::coroutine::{
    CleanupRegion, CoroutineCode, Instr, IteratorClose, LoopBinding, LoopInfo, SuspendKind,
    awaited_result_name, next_result_name, temp_name,
};
use super::eval::{AssignmentReference, Completion};
use super::for_in::ForInCursor;
use super::types::{
    Binding, CallFrame, ClassFrame, Environment, EnvironmentRecord, ScopeResource, UserFunction,
};
use crate::parser::{BindingTarget, FunctionKind, PropertyKey, VariableKind};
use crate::value::ObjectHost;
use crate::{JsError, JsErrorKind, JsValue, ObjectId};
use render_dom::Dom;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

/// How a coroutine is continued.
#[derive(Clone, Debug)]
pub(super) enum Resume {
    Next(JsValue),
    Throw(JsValue),
    Return(JsValue),
}

/// Why a run stopped.
#[derive(Clone, Debug)]
pub(super) enum CoStep {
    Yield(JsValue),
    /// Synchronous yield* exposes the actual inner `IteratorResult` object.
    YieldDelegateResult(ObjectId),
    Await(JsValue),
    Complete(JsValue),
}

enum Flow {
    Next,
    Suspend(CoStep),
    Done(JsValue),
}

/// An abrupt completion travelling outwards from the current position.
#[derive(Clone, Debug)]
enum Abrupt {
    /// `return value`: runs every enclosing `finally`.
    Return(JsValue),
    /// `break`/`continue` to the loop `label` names, or the innermost one.
    Jump {
        label: Option<Rc<str>>,
        is_continue: bool,
    },
    /// A `break`/`continue` whose loop has been left: resume at `pc`.
    Goto(usize),
    /// A throw: runs `catch` and `finally` handlers and closes loops.
    Throw(JsError),
}

/// What a coroutine does when the `await` it is suspended on settles.
#[derive(Clone, Debug)]
enum AfterAwait {
    /// A `for await` loop closing its iterator. The awaited `return()` result
    /// must be an object unless the completion being carried is a throw, and
    /// the completion then continues outwards.
    CloseIterator(Abrupt),
    /// An async generator resumed at `yield` with `return v`: the awaited value
    /// becomes the return value (ECMA-262 27.6.3.8, `AsyncGeneratorUnwrapYieldResumption`).
    YieldReturn,
    /// An async `yield*` awaiting the result of its inner `next`, `throw` or
    /// `return` call (ECMA-262 15.5.5 step 8.a.ii). `is_return` marks a `return`
    /// call, whose done result ends the body instead of the `yield*`.
    DelegateResult { is_return: bool },
    /// An async `yield*` resumed with `return v`: `v` is awaited first, and the
    /// settled value is delegated as a return, or a rejection as a throw
    /// (`AsyncGeneratorUnwrapYieldResumption`).
    DelegateUnwrap,
    /// An async `yield*` resumed with `return` on an iterator with no `return`
    /// method: the awaited value is returned from the body (step 7.c.iii.2).
    ReturnAwaited,
    /// An async `yield*` resumed with `throw` on an iterator with no `throw`
    /// method: the awaited `return()` result closes the iterator, and the
    /// protocol violation is thrown (step 7.b.iii).
    MissingThrow,
    /// An `await using` disposal in the scope's disposal region at `slot` awaits
    /// its result (`Dispose`, ECMA-262 14.3.3.1). A rejection is a disposal
    /// throw, and disposal continues with the next resource either way.
    DisposeAwait { slot: usize },
}

/// Suspend the coroutine until `result` settles, then handle it as an inner
/// result of an async `yield*` ([`AfterAwait::DelegateResult`]).
fn await_delegate_result(co: &mut Coroutine, result: JsValue, is_return: bool) -> Flow {
    co.after_await = Some(AfterAwait::DelegateResult { is_return });
    Flow::Suspend(CoStep::Await(result))
}

/// The hidden binding a suspended `yield*` delivers its final value to.
fn delegate_target(co: &Coroutine) -> Result<Rc<str>, JsError> {
    match co.code.instrs.get(co.pc) {
        Some(Instr::Suspend { target, .. }) => Ok(target.clone()),
        _ => Err(JsError::type_error(
            "coroutine resumed away from a suspension",
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoState {
    /// Created, body not started.
    Start,
    /// Stopped at the `Suspend` instruction at `pc`.
    Suspended,
    Done,
}

#[derive(Clone, Debug)]
struct Handler {
    catch_pc: Option<usize>,
    finally_pc: Option<usize>,
    slot: usize,
    scope_depth: usize,
    loop_depth: usize,
}

#[derive(Debug)]
struct LoopEntry {
    info: Rc<LoopInfo>,
    scope_depth: usize,
    handler_depth: usize,
    /// Cleared while the loop fetches its next value: an error there does not
    /// close the iterator (ECMA-262 14.7.5.7 ForIn/OfBodyEvaluation).
    closable: bool,
}

/// Set whether the innermost loop closes its iterator if left abruptly.
fn set_loop_closable(co: &mut Coroutine, closable: bool) {
    if let Some(entry) = co.loops.last_mut() {
        entry.closable = closable;
    }
}

/// A generator or async function activation.
#[derive(Debug)]
pub(super) struct Coroutine {
    code: Rc<CoroutineCode>,
    pc: usize,
    state: CoState,
    /// The scope chain while suspended; empty while running (the live chain
    /// is `JsRuntime::environment`) and once done.
    pub(super) environment: Vec<Environment>,
    call_environment: Environment,
    class_frame: ClassFrame,
    /// Nested class-key evaluations may suspend with the private class frame
    /// active. The class roots are also pinned in hidden lexical bindings.
    class_key_frames: Vec<(usize, ClassFrame)>,
    prepared_classes: BTreeMap<usize, PreparedClass>,
    handlers: Vec<Handler>,
    loops: Vec<LoopEntry>,
    /// Actual references for destructuring targets across suspension. Their
    /// object roots live in the call environment, not only this Rust map.
    pattern_references: BTreeMap<usize, AssignmentReference>,
    object_patterns: BTreeMap<usize, ObjectPatternState>,
    for_in_cursors: BTreeMap<usize, ForInLoopState>,
    /// The promise an async function resolves with its result.
    promise: Option<usize>,
    label: Rc<str>,
    /// Set while suspended on an `await` whose settlement needs more than
    /// resuming the body (see [`AfterAwait`]).
    after_await: Option<AfterAwait>,
}

/// An enumeration and (for an assignment head) its compiler-owned key slot.
/// Both must be discarded even when a coroutine is abandoned mid-instruction.
#[derive(Debug)]
struct ForInLoopState {
    cursor: ForInCursor,
    temporary: Option<String>,
}

/// Property names contain no GC-managed object handles; the source and its
/// boxed receiver are rooted in the coroutine's hidden bindings instead.
#[derive(Debug, Default)]
struct ObjectPatternState {
    excluded: Vec<PropertyName>,
    current_key: Option<PropertyName>,
}

/// What a `finally` block must do when it ends.
enum Pending {
    Normal,
    Throw(JsValue),
    Return(JsValue),
    Jump {
        is_continue: bool,
        label: Option<Rc<str>>,
    },
}

const PENDING_NORMAL: f64 = 0.0;
const PENDING_THROW: f64 = 1.0;
const PENDING_RETURN: f64 = 2.0;
const PENDING_BREAK: f64 = 3.0;
const PENDING_CONTINUE: f64 = 4.0;

fn hidden_binding(value: JsValue) -> Binding {
    Binding {
        value,
        mutable: true,
        initialized: true,
        kind: VariableKind::Var,
    }
}

impl Coroutine {
    fn set_hidden(&self, name: &str, value: JsValue) {
        self.call_environment
            .borrow_mut()
            .bindings
            .insert(Rc::from(name), hidden_binding(value));
    }

    fn hidden(&self, name: &str) -> JsValue {
        self.call_environment
            .borrow()
            .bindings
            .get(name)
            .map_or(JsValue::Undefined, |binding| binding.value.clone())
    }

    fn clear_hidden(&self, name: &str) {
        self.call_environment.borrow_mut().bindings.remove(name);
    }

    fn clear_for_in_cursor(&mut self, slot: Option<usize>) {
        if let Some(slot) = slot {
            if let Some(state) = self.for_in_cursors.remove(&slot)
                && let Some(temporary) = state.temporary
            {
                self.clear_hidden(&temporary);
            }
            self.clear_hidden(&format!("%in{slot}"));
        }
    }

    fn remember_pattern_reference(&mut self, slot: usize, reference: AssignmentReference) {
        for (index, object) in reference.object_roots().into_iter().flatten().enumerate() {
            self.set_hidden(&format!("%r{slot}:{index}"), JsValue::Object(object));
        }
        self.pattern_references.insert(slot, reference);
    }

    fn clear_pattern_reference(&self, slot: usize, reference: &AssignmentReference) {
        for index in 0..reference.object_roots().into_iter().flatten().count() {
            self.clear_hidden(&format!("%r{slot}:{index}"));
        }
    }

    fn clear_pattern_references(&mut self) {
        for (slot, reference) in std::mem::take(&mut self.pattern_references) {
            self.clear_pattern_reference(slot, &reference);
        }
    }

    fn clear_temporary_region(&mut self, region: CleanupRegion, abrupt: bool) {
        let CleanupRegion { slot, temps } = region;
        self.clear_hidden(&format!("%i{slot}"));
        self.clear_hidden(&format!("%n{slot}"));
        self.clear_hidden(&format!("%o{slot}"));
        self.clear_hidden(&format!("%s{slot}"));
        self.object_patterns.remove(&slot);
        if self.prepared_classes.remove(&slot).is_some() {
            self.class_key_frames.retain(|(active, _)| *active != slot);
            self.clear_hidden(&format!("%class-constructor{slot}"));
            self.clear_hidden(&format!("%class-prototype{slot}"));
        }
        for index in temps.first..temps.end {
            self.clear_hidden(&temp_name(index));
        }
        if abrupt && let Some(index) = temps.result {
            self.clear_hidden(&temp_name(index));
        }
    }

    fn clear_abandoned_temporary_regions(&mut self) {
        self.clear_pattern_references();
        while let Some(entry) = self.loops.pop() {
            self.clear_for_in_cursor(entry.info.for_in_slot);
            if let Some(region) = entry.info.cleanup {
                self.clear_temporary_region(region, true);
            }
        }
        // A step limit may interrupt between ForInInit and EnterLoop. Such
        // a cursor is not in the loop stack yet, but is still owned here.
        while let Some((&slot, _)) = self.for_in_cursors.first_key_value() {
            self.clear_for_in_cursor(Some(slot));
        }
        self.clear_hidden("%abrupt");
    }

    // The pending return/throw value must survive arbitrary iterator return()
    // hooks, and especially an AsyncIteratorClose suspension.
    fn root_abrupt(&self, abrupt: &Abrupt) {
        let value = match abrupt {
            Abrupt::Return(value) => Some(value),
            Abrupt::Throw(error) => error.thrown_value(),
            Abrupt::Jump { .. } | Abrupt::Goto(_) => None,
        };
        if let Some(JsValue::Object(object)) = value {
            self.set_hidden("%abrupt", JsValue::Object(*object));
        } else {
            self.clear_hidden("%abrupt");
        }
    }

    fn set_pending(&self, slot: usize, pending: Pending) {
        let (kind, value, label) = match pending {
            Pending::Normal => (PENDING_NORMAL, JsValue::Undefined, JsValue::Undefined),
            Pending::Throw(value) => (PENDING_THROW, value, JsValue::Undefined),
            Pending::Return(value) => (PENDING_RETURN, value, JsValue::Undefined),
            Pending::Jump { is_continue, label } => (
                if is_continue {
                    PENDING_CONTINUE
                } else {
                    PENDING_BREAK
                },
                JsValue::Undefined,
                label.map_or(JsValue::Undefined, |label| {
                    JsValue::String((label.to_string()).into())
                }),
            ),
        };
        self.set_hidden(&format!("%p{slot}"), JsValue::Number(kind));
        self.set_hidden(&format!("%v{slot}"), value);
        self.set_hidden(&format!("%l{slot}"), label);
    }

    fn pending(&self, slot: usize) -> Pending {
        let kind = match self.hidden(&format!("%p{slot}")) {
            JsValue::Number(kind) => kind,
            _ => PENDING_NORMAL,
        };
        let value = self.hidden(&format!("%v{slot}"));
        if kind == PENDING_THROW {
            Pending::Throw(value)
        } else if kind == PENDING_RETURN {
            Pending::Return(value)
        } else if kind == PENDING_BREAK || kind == PENDING_CONTINUE {
            let label = match self.hidden(&format!("%l{slot}")) {
                JsValue::String(label) => Some(Rc::from(label.to_lossy().as_str())),
                _ => None,
            };
            Pending::Jump {
                is_continue: kind == PENDING_CONTINUE,
                label,
            }
        } else {
            Pending::Normal
        }
    }
}

impl JsRuntime {
    /// Called from `call_user` with the callee's scope chain installed: turn
    /// the activation into a generator object or run an async function to its
    /// first `await`.
    pub(super) fn start_coroutine(
        &mut self,
        dom: &mut Dom,
        callee: ObjectId,
        function_index: usize,
        function: &UserFunction,
        call_environment: &Environment,
    ) -> Result<JsValue, JsError> {
        // OrdinaryCreateFromConstructor: a generator object inherits from the
        // callee's own `prototype` when that is an object (ECMA-262 27.3.3.1, 27.6.3.1).
        let generator_prototype = match function.kind {
            FunctionKind::Generator | FunctionKind::AsyncGenerator => {
                match self.get_member(dom, callee, "prototype")? {
                    JsValue::Object(prototype) => Some(prototype),
                    _ => None,
                }
            }
            FunctionKind::Normal | FunctionKind::Async => None,
        };
        let is_async_generator = function.kind == FunctionKind::AsyncGenerator;
        let code = if let Some(code) = self.coroutine_code.get(&function_index) {
            code.clone()
        } else {
            let code = Rc::new(super::coroutine::Compiler::compile(
                &function.body,
                is_async_generator,
            )?);
            self.coroutine_code.insert(function_index, code.clone());
            code
        };
        let label: Rc<str> = match &function.name {
            Some(name) => Rc::from(name.as_str()),
            None => Rc::from(format!("<anonymous fn #{function_index}>")),
        };
        let id = self.coroutines.len();
        self.coroutines.push(Some(Coroutine {
            code,
            pc: 0,
            state: CoState::Start,
            environment: self.environment.clone(),
            call_environment: call_environment.clone(),
            class_frame: self.class_frames.last().cloned().unwrap_or_default(),
            handlers: Vec::new(),
            loops: Vec::new(),
            class_key_frames: Vec::new(),
            prepared_classes: BTreeMap::new(),
            pattern_references: BTreeMap::new(),
            object_patterns: BTreeMap::new(),
            for_in_cursors: BTreeMap::new(),
            promise: None,
            label,
            after_await: None,
        }));
        if function.kind == FunctionKind::Generator {
            self.ensure_heap_capacity(1)?;
            return Ok(JsValue::Object(
                self.realm.generator_object(id, generator_prototype),
            ));
        }
        if is_async_generator {
            self.ensure_heap_capacity(1)?;
            self.start_async_generator(id);
            return Ok(JsValue::Object(
                self.realm.async_generator_object(id, generator_prototype),
            ));
        }
        let (promise, result) = self.create_promise()?;
        if let Some(Some(coroutine)) = self.coroutines.get_mut(id) {
            coroutine.promise = Some(promise);
        }
        self.async_continue(dom, id, Resume::Next(JsValue::Undefined));
        Ok(result)
    }

    /// Run the body of an asynchronous module (ECMA-262 16.2.1.5.3.2 AsyncBlockStart):
    /// the body starts now in the module's environment, and its completion
    /// settles `promise`.
    pub(super) fn start_module_coroutine(
        &mut self,
        dom: &mut Dom,
        code: std::rc::Rc<super::coroutine::CoroutineCode>,
        environment: Environment,
        promise: usize,
        label: &str,
    ) {
        let id = self.coroutines.len();
        self.coroutines.push(Some(Coroutine {
            code,
            pc: 0,
            state: CoState::Start,
            environment: vec![environment.clone()],
            call_environment: environment,
            class_frame: ClassFrame {
                strict: true,
                ..ClassFrame::default()
            },
            handlers: Vec::new(),
            loops: Vec::new(),
            class_key_frames: Vec::new(),
            prepared_classes: BTreeMap::new(),
            pattern_references: BTreeMap::new(),
            object_patterns: BTreeMap::new(),
            for_in_cursors: BTreeMap::new(),
            promise: Some(promise),
            label: Rc::from(label),
            after_await: None,
        }));
        self.async_continue(dom, id, Resume::Next(JsValue::Undefined));
    }

    // -------------------------------------------------------------- generators

    /// `%GeneratorPrototype%.next/return/throw`.
    pub(super) fn generator_resume(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        resume: Resume,
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::Generator(id)) = self.realm.host(receiver) else {
            return Err(JsError::type_error("incompatible Generator receiver"));
        };
        let state = match self.coroutines.get(id) {
            Some(Some(coroutine)) => coroutine.state,
            Some(None) => return Err(JsError::type_error("Generator is already running")),
            None => return Err(JsError::type_error("Generator refers to unknown state")),
        };
        match (state, resume) {
            (CoState::Done, Resume::Next(_)) => self.iteration_result(JsValue::Undefined, true),
            (CoState::Done, Resume::Throw(value)) => Err(JsError::thrown(value)),
            (CoState::Done, Resume::Return(value)) => self.iteration_result(value, true),
            (CoState::Start, Resume::Return(value)) => {
                self.finish_coroutine(id);
                self.iteration_result(value, true)
            }
            (CoState::Start, Resume::Throw(value)) => {
                self.finish_coroutine(id);
                Err(JsError::thrown(value))
            }
            (_, resume) => match self.drive(dom, id, resume)? {
                CoStep::Yield(value) => self.iteration_result(value, false),
                CoStep::YieldDelegateResult(result) => Ok(JsValue::Object(result)),
                CoStep::Complete(value) => self.iteration_result(value, true),
                CoStep::Await(_) => Err(JsError::type_error("await in a synchronous generator")),
            },
        }
    }

    pub(super) fn finish_coroutine(&mut self, id: usize) {
        if let Some(Some(coroutine)) = self.coroutines.get_mut(id) {
            coroutine.state = CoState::Done;
            coroutine.clear_abandoned_temporary_regions();
            coroutine.environment.clear();
            coroutine.loops.clear();
            coroutine.handlers.clear();
        }
    }

    pub(super) fn iteration_result(
        &mut self,
        value: JsValue,
        done: bool,
    ) -> Result<JsValue, JsError> {
        self.iterator_result(value, done)
    }

    // ------------------------------------------------------------------- async

    /// Run an async function until its next `await` (or its end) and arrange
    /// for the awaited promise to continue it.
    pub(super) fn async_continue(&mut self, dom: &mut Dom, id: usize, resume: Resume) {
        if self.async_generator_state(id).is_some() {
            self.async_generator_continue(dom, id, resume);
            return;
        }
        let promise = self
            .coroutines
            .get(id)
            .and_then(Option::as_ref)
            .and_then(|coroutine| coroutine.promise);
        let mut resume = resume;
        let outcome = loop {
            match self.drive(dom, id, resume) {
                Ok(CoStep::Await(value)) => match self.await_value(dom, id, &value) {
                    Ok(()) => break Ok(None),
                    // A failing `PromiseResolve` throws at the `await`, where
                    // the body's own `catch` can see it.
                    Err(error) => resume = Resume::Throw(self.error_value(&error)),
                },
                Ok(CoStep::Complete(value)) => break Ok(Some(value)),
                Ok(CoStep::Yield(_) | CoStep::YieldDelegateResult(_)) => {
                    break Err(JsError::type_error("yield in an async function"));
                }
                Err(error) => break Err(error),
            }
        };
        let Some(promise) = promise else {
            return;
        };
        match outcome {
            Ok(None) => {}
            Ok(Some(value)) => {
                if let Err(error) = self.resolve_promise_with(dom, promise, &value) {
                    self.reject_with_error(promise, &error);
                }
            }
            Err(error) => self.reject_with_error(promise, &error),
        }
    }

    /// The value a script sees for `error`: the thrown value, or an Error object.
    pub(super) fn error_value(&mut self, error: &JsError) -> JsValue {
        self.error_to_thrown_value(error)
            .unwrap_or_else(|_| JsValue::String((error.message().to_owned()).into()))
    }

    fn reject_with_error(&mut self, promise: usize, error: &JsError) {
        let reason = self.error_value(error);
        self.reject_promise(promise, &reason);
    }

    /// `await value`: subscribe the coroutine to `PromiseResolve(value)`.
    pub(super) fn await_value(
        &mut self,
        dom: &mut Dom,
        id: usize,
        value: &JsValue,
    ) -> Result<(), JsError> {
        let promise = self.promise_resolve(dom, value)?;
        self.ensure_heap_capacity(2)?;
        let on_fulfilled = self.realm.async_resume(id, false);
        let on_rejected = self.realm.async_resume(id, true);
        self.perform_promise_then(
            promise,
            &[JsValue::Object(on_fulfilled), JsValue::Object(on_rejected)],
        )?;
        Ok(())
    }

    /// ECMA-262 `PromiseResolve(%Promise%, value)`, including thenable adoption.
    pub(super) fn promise_resolve(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<ObjectId, JsError> {
        if let JsValue::Object(object) = value
            && matches!(self.realm.host(*object), Some(ObjectHost::Promise(_)))
        {
            // ECMA-262 27.2.4.7.1: a promise is returned as it is only when its
            // `constructor` is %Promise%; a subclass instance is wrapped.
            let constructor = self.get_member(dom, *object, "constructor")?;
            if let JsValue::Object(constructor) = constructor
                && matches!(
                    self.realm.host(constructor),
                    Some(ObjectHost::PromiseConstructor)
                )
            {
                return Ok(*object);
            }
        }
        let (index, wrapper) = self.create_promise()?;
        let JsValue::Object(wrapper) = wrapper else {
            unreachable!("create_promise returns a promise object");
        };
        self.resolve_promise_with(dom, index, value)?;
        Ok(wrapper)
    }

    // ------------------------------------------------------------------ driver

    /// Continue coroutine `id` until it suspends, finishes or throws.
    pub(super) fn drive(
        &mut self,
        dom: &mut Dom,
        id: usize,
        resume: Resume,
    ) -> Result<CoStep, JsError> {
        let Some(slot) = self.coroutines.get_mut(id) else {
            return Err(JsError::type_error("coroutine refers to unknown state"));
        };
        let Some(mut coroutine) = slot.take() else {
            return Err(JsError::type_error("generator is already running"));
        };
        // A nested generator removes its caller's running coroutine from
        // the active scope chain. Keep that caller's lexical values visible
        // to GC until the outer chain has been restored.
        let depth = self.suspend_scopes();
        let outer_environment = std::mem::replace(
            &mut self.environment,
            std::mem::take(&mut coroutine.environment),
        );
        let class_depth = self.class_frames.len();
        self.class_frames.push(coroutine.class_frame.clone());
        self.class_frames.extend(
            coroutine
                .class_key_frames
                .iter()
                .map(|(_, frame)| frame.clone()),
        );
        self.call_stack
            .push(CallFrame::Label(coroutine.label.clone()));
        let result = self.run(dom, &mut coroutine, resume);
        self.call_stack.pop();
        self.class_frames.truncate(class_depth);
        coroutine.environment = std::mem::replace(&mut self.environment, outer_environment);
        self.resume_scopes(depth);
        if matches!(result, Ok(CoStep::Complete(_)) | Err(_)) {
            coroutine.state = CoState::Done;
            coroutine.clear_abandoned_temporary_regions();
            coroutine.environment.clear();
            coroutine.loops.clear();
            coroutine.handlers.clear();
        } else {
            coroutine.state = CoState::Suspended;
        }
        self.coroutines[id] = Some(coroutine);
        result
    }

    fn run(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        resume: Resume,
    ) -> Result<CoStep, JsError> {
        let mut action = if co.state == CoState::Start {
            Ok(Flow::Next)
        } else {
            self.apply_resume(dom, co, resume)
        };
        loop {
            match action {
                Ok(Flow::Next) => {}
                Ok(Flow::Suspend(step)) => return Ok(step),
                Ok(Flow::Done(value)) => return Ok(CoStep::Complete(value)),
                Err(error) => {
                    // The error goes to the innermost handler; with none left
                    // it leaves the coroutine.
                    action = Ok(self.unwind(dom, co, Abrupt::Throw(error))?);
                    continue;
                }
            }
            self.consume_step()?;
            action = self.step(dom, co);
        }
    }

    /// Deliver the value a suspended coroutine was resumed with.
    fn apply_resume(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        resume: Resume,
    ) -> Result<Flow, JsError> {
        if let Some(after) = co.after_await.take() {
            return self.resume_after_await(dom, co, after, resume);
        }
        let Instr::Suspend { kind, target, .. } = co.code.instrs[co.pc].clone() else {
            return Err(JsError::type_error(
                "coroutine resumed away from a suspension",
            ));
        };
        if kind == SuspendKind::YieldDelegate {
            return self.delegate_step(dom, co, resume, &target);
        }
        if kind == SuspendKind::AsyncYieldDelegate {
            return match resume {
                // AsyncGeneratorUnwrapYieldResumption: a `return` value is
                // awaited before the inner iterator sees it.
                Resume::Return(value) => {
                    co.after_await = Some(AfterAwait::DelegateUnwrap);
                    Ok(Flow::Suspend(CoStep::Await(value)))
                }
                resume => self.async_delegate_step(dom, co, resume),
            };
        }
        match resume {
            Resume::Next(value) => {
                co.set_hidden(&target, value);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Resume::Throw(value) => Err(JsError::thrown(value)),
            // ECMA-262 27.6.3.8: an async generator awaits a `return` value
            // before the return takes effect.
            Resume::Return(value) if kind == SuspendKind::AsyncYield => {
                co.after_await = Some(AfterAwait::YieldReturn);
                Ok(Flow::Suspend(CoStep::Await(value)))
            }
            Resume::Return(value) => self.do_return(dom, co, value),
        }
    }

    /// Continue after an `await` that [`AfterAwait`] said needs more than the
    /// body resuming with the settled value.
    fn resume_after_await(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        after: AfterAwait,
        resume: Resume,
    ) -> Result<Flow, JsError> {
        match (after, resume) {
            (AfterAwait::YieldReturn, Resume::Next(value)) => {
                self.unwind(dom, co, Abrupt::Return(value))
            }
            (AfterAwait::YieldReturn, Resume::Throw(value)) => {
                self.unwind(dom, co, Abrupt::Throw(JsError::thrown(value)))
            }
            (AfterAwait::YieldReturn, Resume::Return(_)) => Err(JsError::type_error(
                "coroutine resumed with an unexpected return",
            )),
            (AfterAwait::DelegateResult { is_return }, Resume::Next(result)) => {
                self.delegate_result(dom, co, &result, is_return)
            }
            (AfterAwait::DelegateUnwrap, Resume::Next(value)) => {
                self.async_delegate_step(dom, co, Resume::Return(value))
            }
            (AfterAwait::DelegateUnwrap, Resume::Throw(reason)) => {
                self.async_delegate_step(dom, co, Resume::Throw(reason))
            }
            (AfterAwait::ReturnAwaited, Resume::Next(value)) => self.do_return(dom, co, value),
            (AfterAwait::MissingThrow, Resume::Next(JsValue::Object(_))) => Err(
                JsError::type_error("the iterator does not provide a 'throw' method"),
            ),
            (AfterAwait::MissingThrow, Resume::Next(_)) => {
                Err(JsError::type_error("iterator result is not an object"))
            }
            (
                AfterAwait::DelegateResult { .. }
                | AfterAwait::ReturnAwaited
                | AfterAwait::MissingThrow,
                Resume::Throw(reason),
            ) => self.unwind(dom, co, Abrupt::Throw(JsError::thrown(reason))),
            (
                AfterAwait::DelegateResult { .. }
                | AfterAwait::DelegateUnwrap
                | AfterAwait::ReturnAwaited
                | AfterAwait::MissingThrow,
                Resume::Return(_),
            ) => Err(JsError::type_error(
                "coroutine resumed with an unexpected return",
            )),
            (AfterAwait::DisposeAwait { slot }, Resume::Next(_)) => {
                self.dispose_scope_step(dom, co, slot)
            }
            (AfterAwait::DisposeAwait { slot }, Resume::Throw(reason)) => {
                self.fold_pending_disposal(co, slot, reason)?;
                self.dispose_scope_step(dom, co, slot)
            }
            (AfterAwait::DisposeAwait { .. }, Resume::Return(_)) => Err(JsError::type_error(
                "coroutine resumed with an unexpected return",
            )),
            (AfterAwait::CloseIterator(abrupt), resume) => {
                // AsyncIteratorClose: a throw completion already in flight wins
                // over whatever closing produced; otherwise the awaited
                // `return()` result must be an object.
                let abrupt = match (abrupt, resume) {
                    (throw @ Abrupt::Throw(_), _) => throw,
                    (other, Resume::Next(JsValue::Object(_)) | Resume::Return(_)) => other,
                    (_, Resume::Next(_)) => {
                        Abrupt::Throw(JsError::type_error("iterator result is not an object"))
                    }
                    (_, Resume::Throw(reason)) => Abrupt::Throw(JsError::thrown(reason)),
                };
                self.unwind(dom, co, abrupt)
            }
        }
    }

    // ------------------------------------------------------------ one instruction

    #[allow(clippy::too_many_lines)]
    fn step(&mut self, dom: &mut Dom, co: &mut Coroutine) -> Result<Flow, JsError> {
        // Falling off the end of the body is `return undefined`.
        let Some(instruction) = co.code.instrs.get(co.pc).cloned() else {
            return self.do_return(dom, co, JsValue::Undefined);
        };
        match instruction {
            Instr::Exec(statement) => {
                let completion =
                    self.evaluate_statements(dom, std::slice::from_ref(statement.as_ref()))?;
                match completion {
                    Completion::Normal(_) => {
                        co.pc += 1;
                        Ok(Flow::Next)
                    }
                    Completion::Return(value) => self.do_return(dom, co, value),
                    Completion::TailCall => Err(JsError::type_error("tail call in a coroutine")),
                    Completion::Break(label, _) => self.do_jump(dom, co, label.as_deref(), false),
                    Completion::Continue(label, _) => self.do_jump(dom, co, label.as_deref(), true),
                }
            }
            Instr::Eval(expression) => {
                self.evaluate(dom, &expression)?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::SetTemp(name, expression) => {
                let value = self.evaluate(dom, &expression)?;
                co.set_hidden(&name, value);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::DropTemp(name) => {
                co.clear_hidden(&name);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::SetTempNamed {
                target,
                expression,
                name,
            } => {
                let value = self.evaluate_named(dom, &expression, &name)?;
                co.set_hidden(&target, value);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ClassOpen { binding, info } => {
                co.loops.push(LoopEntry {
                    info,
                    scope_depth: self.environment.len(),
                    handler_depth: co.handlers.len(),
                    closable: false,
                });
                self.push_class_scope(binding.as_deref());
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ClassPrepare {
                slot,
                heritage,
                elements,
            } => {
                let roots = self.transient_roots.len();
                let prepared = self.prepare_class(dom, heritage.as_deref(), &elements);
                if let Ok(prepared) = &prepared {
                    // Preserve even a prototype returned by a getter, which
                    // need not be reachable from the superclass afterward.
                    for (name, object) in [
                        (
                            format!("%class-constructor{slot}"),
                            prepared.super_constructor,
                        ),
                        (format!("%class-prototype{slot}"), prepared.super_prototype),
                    ] {
                        if let Some(object) = object {
                            co.set_hidden(&name, JsValue::Object(object));
                        }
                    }
                    let frame = self.class_key_frame(prepared);
                    self.class_frames.push(frame.clone());
                    co.class_key_frames.push((slot, frame));
                    co.prepared_classes.insert(slot, prepared.clone());
                }
                self.transient_roots.truncate(roots);
                prepared?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ClassKey { target, expression } => {
                let value = self.evaluate(dom, &expression)?;
                let roots = self.transient_roots.len();
                self.pin_value(&value);
                let key = self.to_property_key_value(dom, value);
                self.transient_roots.truncate(roots);
                co.set_hidden(&target, key?);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ClassFinish { class, target } => {
                // On error the region remains on the unwind stack; the same
                // private scope is removed whether a key throws or the body
                // completes. Keys in this residual class are primitive temps.
                let prepared = co
                    .prepared_classes
                    .get(&class.slot)
                    .expect("prepared class");
                let roots = self.transient_roots.len();
                let value = self.finish_prepared_class_in_active_frame(
                    dom,
                    class.binding.as_deref(),
                    class.function_name.as_deref(),
                    prepared,
                    &class.elements,
                );
                self.transient_roots.truncate(roots);
                let value = value?;
                self.attach_function_source(&value, &class.source);
                co.set_hidden(&target, value);
                self.environment.pop();
                let entry = co.loops.pop().expect("class has its cleanup region");
                let region = entry.info.cleanup.expect("class temporary region");
                self.leave_class_key_region(co, region);
                co.clear_temporary_region(region, false);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::PatternOpen { source, info } => {
                let slot = info.iterator.expect("pattern has an iterator").slot;
                // Start cleanup before GetIterator so an abrupt acquisition
                // releases the RHS without closing a record that never existed.
                co.loops.push(LoopEntry {
                    info,
                    scope_depth: self.environment.len(),
                    handler_depth: co.handlers.len(),
                    closable: false,
                });
                let value = self.evaluate(dom, &source)?;
                let Some((iterator, next)) = self.get_iterator_record(dom, &value)? else {
                    return Err(JsError::type_error(format!(
                        "{} is not iterable",
                        value.to_js_string()
                    )));
                };
                co.set_hidden(&format!("%i{slot}"), JsValue::Object(iterator));
                co.set_hidden(&format!("%n{slot}"), next);
                set_loop_closable(co, true);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::PatternStep { slot, target } => {
                let value = self.pattern_step(dom, co, slot, target.is_some())?;
                if let Some(target) = target {
                    co.set_hidden(&target, value.unwrap_or(JsValue::Undefined));
                }
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::PatternRest { slot, target } => {
                let array = self.pattern_rest(dom, co, slot)?;
                co.set_hidden(&target, JsValue::Object(array));
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ObjectPatternOpen { source, info } => {
                let slot = info.cleanup.expect("object pattern region").slot;
                co.loops.push(LoopEntry {
                    info,
                    scope_depth: self.environment.len(),
                    handler_depth: co.handlers.len(),
                    closable: false,
                });
                let value = self.evaluate(dom, &source)?;
                let object = self.to_object(&value)?;
                co.set_hidden(&format!("%o{slot}"), JsValue::Object(object));
                co.set_hidden(&format!("%s{slot}"), value);
                co.object_patterns
                    .insert(slot, ObjectPatternState::default());
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ObjectPatternKey { slot, key } => {
                let key = match key {
                    PropertyKey::Static(key) => PropertyName::String(key.as_str().to_owned()),
                    PropertyKey::Computed(expression) => {
                        let computed = self.evaluate(dom, &expression)?;
                        self.property_name_of(dom, computed)?
                    }
                    PropertyKey::Spread | PropertyKey::Private(_) => {
                        unreachable!("object assignment has an ordinary property key")
                    }
                };
                let state = co
                    .object_patterns
                    .get_mut(&slot)
                    .expect("object pattern state");
                state.excluded.push(key.clone());
                state.current_key = Some(key);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ObjectPatternGet { slot, target } => {
                let JsValue::Object(object) = co.hidden(&format!("%o{slot}")) else {
                    unreachable!("object pattern has a rooted receiver");
                };
                let receiver = co.hidden(&format!("%s{slot}"));
                let key = co
                    .object_patterns
                    .get_mut(&slot)
                    .expect("object pattern state")
                    .current_key
                    .take()
                    .expect("object pattern selected its key");
                let value = self.get_property_from(dom, object, &key, receiver)?;
                co.set_hidden(&target, value);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ObjectPatternRest { slot, target } => {
                let source = co.hidden(&format!("%s{slot}"));
                let excluded = &co
                    .object_patterns
                    .get(&slot)
                    .expect("object pattern state")
                    .excluded;
                let rest = self.create_object_rest(dom, &source, excluded)?;
                co.set_hidden(&target, JsValue::Object(rest));
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::PatternFinish { slot } => {
                let entry = co.loops.pop().expect("pattern has its unwind region");
                let region = entry.info.cleanup.expect("pattern has a cleanup region");
                debug_assert_eq!(region.slot, slot);
                // Pop before calling return: an abrupt close must not close it twice.
                let result = if entry.closable {
                    self.close_iterator(dom, co, slot)
                } else {
                    Ok(())
                };
                co.clear_temporary_region(region, result.is_err());
                result?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::CapturePatternReference { slot, target } => {
                let reference = self.resolve_assignment_reference(dom, &target)?;
                co.remember_pattern_reference(slot, reference);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::AssignPatternReference { slot, value } => {
                let value = self.evaluate(dom, &value)?;
                let reference = co
                    .pattern_references
                    .remove(&slot)
                    .expect("pattern assignment has a captured reference");
                // Keep the reference roots in the live environment across a
                // setter, proxy trap or key coercion, releasing them afterwards.
                let result = self.write_assignment_reference(dom, &reference, value);
                co.clear_pattern_reference(slot, &reference);
                result?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::Suspend {
                kind,
                argument,
                target,
            } => {
                let value = match argument {
                    Some(argument) => self.evaluate(dom, &argument)?,
                    None => JsValue::Undefined,
                };
                match kind {
                    SuspendKind::Yield | SuspendKind::AsyncYield => {
                        Ok(Flow::Suspend(CoStep::Yield(value)))
                    }
                    SuspendKind::Await => Ok(Flow::Suspend(CoStep::Await(value))),
                    SuspendKind::YieldDelegate => {
                        let (iterator, next) = self.delegate_iterator(dom, &value)?;
                        co.set_hidden("%di", JsValue::Object(iterator));
                        co.set_hidden("%dn", JsValue::Object(next));
                        self.delegate_step(dom, co, Resume::Next(JsValue::Undefined), &target)
                    }
                    SuspendKind::AsyncYieldDelegate => {
                        let (iterator, next) = self.async_delegate_iterator(dom, &value)?;
                        co.set_hidden("%di", JsValue::Object(iterator));
                        co.set_hidden("%dn", JsValue::Object(next));
                        self.async_delegate_step(dom, co, Resume::Next(JsValue::Undefined))
                    }
                }
            }
            Instr::Jump(target) => {
                co.pc = target;
                Ok(Flow::Next)
            }
            Instr::JumpIfFalse(condition, target) => {
                if self.evaluate(dom, &condition)?.is_truthy() {
                    co.pc += 1;
                } else {
                    co.pc = target;
                }
                Ok(Flow::Next)
            }
            Instr::JumpIfTrue(condition, target) => {
                if self.evaluate(dom, &condition)?.is_truthy() {
                    co.pc = target;
                } else {
                    co.pc += 1;
                }
                Ok(Flow::Next)
            }
            Instr::JumpIfNullish(expression, target) => {
                if matches!(
                    self.evaluate(dom, &expression)?,
                    JsValue::Null | JsValue::Undefined
                ) {
                    co.pc = target;
                } else {
                    co.pc += 1;
                }
                Ok(Flow::Next)
            }
            Instr::PrepareCallReference {
                expression,
                value,
                receiver,
            } => {
                let (callee, this_value) = self
                    .resolve_call_target(dom, &expression, false)?
                    .ok_or_else(|| JsError::type_error("cannot resolve prepared call reference"))?;
                co.set_hidden(&value, callee);
                co.set_hidden(&receiver, this_value);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::BeginCallArguments(name) => {
                self.ensure_heap_capacity(1)?;
                let array = self.realm.create_array();
                // This fresh native array is internal and never exposed to
                // script; dense slots keep captured values rooted across await.
                co.set_hidden(&name, JsValue::Object(array));
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::CaptureCallArgument { list, expression } => {
                let JsValue::Object(array) = co.hidden(&list) else {
                    return Err(JsError::type_error("prepared call lost its arguments"));
                };
                self.with_transient_roots(&[array], |runtime| {
                    let mut values = Vec::new();
                    runtime.evaluate_argument(dom, &expression, &mut values)?;
                    for value in values {
                        runtime.realm.push_array_literal_element(array, Some(value));
                    }
                    Ok::<(), JsError>(())
                })?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::InvokePreparedCall {
                value,
                receiver,
                arguments,
                target,
                direct_eval,
                strict,
            } => {
                let JsValue::Object(array) = co.hidden(&arguments) else {
                    return Err(JsError::type_error("prepared call lost its arguments"));
                };
                let mut values = Vec::new();
                while let Some(value) = self.realm.dense_array_data(array, values.len()) {
                    values.push(value);
                }
                // Callability is checked only after every argument was evaluated.
                let JsValue::Object(callee) = co.hidden(&value) else {
                    return Err(JsError::type_error("prepared callee is not callable"));
                };
                let result = if direct_eval && self.is_intrinsic_eval(callee) {
                    match values.first() {
                        Some(argument) => self.perform_eval(dom, argument.clone(), strict, true)?,
                        None => JsValue::Undefined,
                    }
                } else {
                    self.call_with_this(dom, callee, &values, co.hidden(&receiver))?
                };
                co.set_hidden(&target, result);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::PushScope(statements) => {
                self.environment
                    .push(Rc::new(RefCell::new(EnvironmentRecord::default())));
                self.instantiate_block_lexicals(statements.iter())?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::PushWith(expression) => {
                let value = self.evaluate(dom, &expression)?;
                let object = self.to_object(&value)?;
                self.environment
                    .push(Rc::new(RefCell::new(EnvironmentRecord {
                        with_object: Some(object),
                        ..EnvironmentRecord::default()
                    })));
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::PopScope => {
                self.environment.pop();
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::EnterLoop(info) => {
                co.loops.push(LoopEntry {
                    info,
                    scope_depth: self.environment.len(),
                    handler_depth: co.handlers.len(),
                    closable: true,
                });
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ExitLoop => {
                if let Some(entry) = co.loops.pop() {
                    co.clear_for_in_cursor(entry.info.for_in_slot);
                }
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::Break(label) => self.do_jump(dom, co, label.as_deref(), false),
            Instr::Continue(label) => self.do_jump(dom, co, label.as_deref(), true),
            Instr::Return(expression) => {
                let value = match expression {
                    Some(expression) => self.evaluate(dom, &expression)?,
                    None => JsValue::Undefined,
                };
                self.do_return(dom, co, value)
            }
            Instr::ForOfInit {
                iterable,
                slot,
                binding,
                is_await,
            } => {
                let value = self.evaluate(dom, &iterable)?;
                let (iterator, next) = if is_await {
                    self.async_delegate_iterator(dom, &value)?
                } else {
                    self.delegate_iterator(dom, &value)?
                };
                if binding.kind == VariableKind::Var {
                    self.create_binding(
                        &binding.name,
                        VariableKind::Var,
                        true,
                        JsValue::Undefined,
                    )?;
                }
                co.set_hidden(&format!("%i{slot}"), JsValue::Object(iterator));
                co.set_hidden(&format!("%n{slot}"), JsValue::Object(next));
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ForOfNext {
                slot,
                binding,
                done_pc,
            } => {
                self.truncate_to_loop(co);
                set_loop_closable(co, false);
                let (JsValue::Object(iterator), JsValue::Object(next)) = (
                    co.hidden(&format!("%i{slot}")),
                    co.hidden(&format!("%n{slot}")),
                ) else {
                    return Err(JsError::type_error("for-of lost its iterator"));
                };
                let result = self.call_with_this(dom, next, &[], JsValue::Object(iterator))?;
                let JsValue::Object(result) = result else {
                    return Err(JsError::type_error("iterator result is not an object"));
                };
                let done = self.get_member(dom, result, "done")?.is_truthy();
                if done {
                    co.pc = done_pc;
                    return Ok(Flow::Next);
                }
                let value = self.get_member(dom, result, "value")?;
                set_loop_closable(co, true);
                self.bind_loop_value(dom, &binding, value)?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ForAwaitCall { slot } => {
                self.truncate_to_loop(co);
                set_loop_closable(co, false);
                let (JsValue::Object(iterator), JsValue::Object(next)) = (
                    co.hidden(&format!("%i{slot}")),
                    co.hidden(&format!("%n{slot}")),
                ) else {
                    return Err(JsError::type_error("for await lost its iterator"));
                };
                let result = self.call_with_this(dom, next, &[], JsValue::Object(iterator))?;
                co.set_hidden(&next_result_name(slot), result);
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ForAwaitBind {
                slot,
                binding,
                done_pc,
            } => {
                let JsValue::Object(result) = co.hidden(&awaited_result_name(slot)) else {
                    return Err(JsError::type_error("iterator result is not an object"));
                };
                let done = self.get_member(dom, result, "done")?.is_truthy();
                if done {
                    co.pc = done_pc;
                    return Ok(Flow::Next);
                }
                let value = self.get_member(dom, result, "value")?;
                set_loop_closable(co, true);
                self.bind_loop_value(dom, &binding, value)?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ForInInit {
                iterable,
                slot,
                binding,
            } => {
                let value = self.evaluate(dom, &iterable)?;
                let cursor = self.create_for_in_cursor(&value)?;
                // Root the actual receiver before any declaration work. No
                // user-accessible Array or snapshot of inherited properties.
                co.set_hidden(
                    &format!("%in{slot}"),
                    cursor.current.map_or(JsValue::Undefined, JsValue::Object),
                );
                co.for_in_cursors.insert(
                    slot,
                    ForInLoopState {
                        cursor,
                        temporary: binding.temporary.then(|| binding.name.clone()),
                    },
                );
                if binding.kind == VariableKind::Var
                    && !binding.temporary
                    && let Err(error) = self.create_binding(
                        &binding.name,
                        VariableKind::Var,
                        true,
                        JsValue::Undefined,
                    )
                {
                    co.clear_for_in_cursor(Some(slot));
                    return Err(error);
                }
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::ForInNext {
                slot,
                binding,
                done_pc,
            } => {
                self.truncate_to_loop(co);
                let cursor = co
                    .for_in_cursors
                    .get_mut(&slot)
                    .ok_or_else(|| JsError::type_error("for-in lost its cursor"))?;
                let result = self.next_for_in_property(dom, &mut cursor.cursor);
                let current = cursor.cursor.current;
                co.set_hidden(
                    &format!("%in{slot}"),
                    current.map_or(JsValue::Undefined, JsValue::Object),
                );
                let Some(property) = result? else {
                    co.pc = done_pc;
                    return Ok(Flow::Next);
                };
                let value = JsValue::String(crate::utf16::JsString::from_key(&property));
                if binding.temporary {
                    co.set_hidden(&binding.name, value);
                } else {
                    self.bind_loop_value(dom, &binding, value)?;
                }
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::CopyScope => {
                if let Some(top) = self.environment.last() {
                    let copy = EnvironmentRecord {
                        bindings: top.borrow().bindings.clone(),
                        function_scope: false,
                        ..EnvironmentRecord::default()
                    };
                    let last = self.environment.len() - 1;
                    self.environment[last] = Rc::new(RefCell::new(copy));
                }
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::TryEnter {
                catch_pc,
                finally_pc,
                slot,
            } => {
                co.handlers.push(Handler {
                    catch_pc,
                    finally_pc,
                    slot,
                    scope_depth: self.environment.len(),
                    loop_depth: co.loops.len(),
                });
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::TryExit {
                finally_pc,
                after_pc,
                slot,
            } => {
                co.handlers.pop();
                match finally_pc {
                    Some(finally_pc) => {
                        co.set_pending(slot, Pending::Normal);
                        co.pc = finally_pc;
                    }
                    None => co.pc = after_pc,
                }
                Ok(Flow::Next)
            }
            Instr::CatchBind { parameter, slot } => {
                let environment = Rc::new(RefCell::new(EnvironmentRecord::default()));
                {
                    let mut scope = environment.borrow_mut();
                    if let BindingTarget::Name(name) = &parameter {
                        scope.simple_catch_parameter = Some(name.clone());
                    }
                    for name in parameter.names() {
                        scope.bindings.insert(
                            Rc::from(name),
                            Binding {
                                value: JsValue::Undefined,
                                mutable: true,
                                initialized: false,
                                kind: VariableKind::Let,
                            },
                        );
                    }
                }
                self.environment.push(environment);
                let thrown = co.hidden(&format!("%e{slot}"));
                self.bind_catch_parameter(dom, Some(&parameter), thrown)?;
                co.pc += 1;
                Ok(Flow::Next)
            }
            Instr::CatchExit {
                finally_pc,
                after_pc,
                slot,
            } => {
                match finally_pc {
                    Some(finally_pc) => {
                        co.handlers.pop();
                        co.set_pending(slot, Pending::Normal);
                        co.pc = finally_pc;
                    }
                    None => co.pc = after_pc,
                }
                Ok(Flow::Next)
            }
            Instr::FinallyEnd { slot } => match co.pending(slot) {
                Pending::Normal => {
                    co.pc += 1;
                    Ok(Flow::Next)
                }
                Pending::Throw(value) => Err(JsError::thrown(value)),
                Pending::Return(value) => self.do_return(dom, co, value),
                Pending::Jump { is_continue, label } => {
                    self.do_jump(dom, co, label.as_deref(), is_continue)
                }
            },
            Instr::DisposeScope { slot } => self.dispose_scope_step(dom, co, slot),
        }
    }

    /// Dispose the innermost scope's resources as the scope is left with the
    /// pending completion of `slot`, last declared first (ECMA-262 9.4.3). A
    /// resource's disposal that throws replaces the completion, or wraps a
    /// pending throw in a `SuppressedError`. An `await using` resource suspends
    /// until its result settles, and the steps resume through
    /// [`AfterAwait::DisposeAwait`]. When none are left, control moves past the
    /// region's `FinallyEnd`, which carries on with the completion.
    fn dispose_scope_step(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        slot: usize,
    ) -> Result<Flow, JsError> {
        loop {
            let scope = self.environment.last().cloned();
            let next = scope
                .as_ref()
                .and_then(|scope| scope.borrow_mut().disposables.pop());
            let Some(ScopeResource { resource, is_async }) = next else {
                co.pc += 1;
                return Ok(Flow::Next);
            };
            let pending_throw = match co.pending(slot) {
                Pending::Throw(value) => Some(value),
                _ => None,
            };
            match self.call_disposer(dom, &resource, pending_throw.as_ref()) {
                // `Dispose` awaits every `await using` result, even one with no method.
                Ok(result) if is_async => {
                    co.after_await = Some(AfterAwait::DisposeAwait { slot });
                    return Ok(Flow::Suspend(CoStep::Await(result)));
                }
                Ok(_) => {}
                Err(error) if error.kind() == JsErrorKind::ResourceLimit => return Err(error),
                Err(error) => {
                    let thrown = self.thrown_value_while_holding(&error, pending_throw.as_ref());
                    self.fold_pending_disposal(co, slot, thrown)?;
                }
            }
        }
    }

    /// Record a disposal that threw `thrown` against the pending completion of
    /// `slot`: over a pending throw the two are wrapped in a `SuppressedError`,
    /// and otherwise the disposal's throw becomes the completion.
    fn fold_pending_disposal(
        &mut self,
        co: &mut Coroutine,
        slot: usize,
        thrown: JsValue,
    ) -> Result<(), JsError> {
        let pending_throw = match co.pending(slot) {
            Pending::Throw(value) => Some(value),
            _ => None,
        };
        let completion = self.fold_disposal_throw(pending_throw, thrown)?;
        co.set_pending(slot, Pending::Throw(completion));
        Ok(())
    }

    /// Leave the single nested class-key frame associated with this region.
    /// Other cleanup regions (destructuring and iterators) have no class frame.
    fn leave_class_key_region(&mut self, co: &Coroutine, region: CleanupRegion) {
        if co
            .class_key_frames
            .last()
            .is_some_and(|(slot, _)| *slot == region.slot)
        {
            self.class_frames.pop();
        }
    }

    /// Drop every scope pushed since the innermost loop was entered, which is
    /// how a loop head starts a fresh iteration.
    fn truncate_to_loop(&mut self, co: &Coroutine) {
        if let Some(entry) = co.loops.last() {
            self.environment.truncate(entry.scope_depth);
        }
    }

    fn bind_loop_value(
        &mut self,
        dom: &mut Dom,
        binding: &LoopBinding,
        value: JsValue,
    ) -> Result<(), JsError> {
        if binding.kind == VariableKind::Var {
            return self.assign_binding(dom, &binding.name, value);
        }
        let environment = Rc::new(RefCell::new(EnvironmentRecord::default()));
        environment.borrow_mut().bindings.insert(
            Rc::from(binding.name.as_str()),
            Binding {
                value: value.clone(),
                mutable: !binding.kind.is_immutable(),
                initialized: true,
                kind: binding.kind,
            },
        );
        if binding.kind.is_disposable() {
            // The iteration's value is a `using` resource of this iteration's scope.
            self.add_disposable_resource(dom, &environment, value, binding.kind)?;
        }
        self.environment.push(environment);
        Ok(())
    }

    /// `IteratorStepValue` for a persistent pattern. On done or an abrupt
    /// next/done/value operation the record is no longer closable.
    fn pattern_step(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        slot: usize,
        want_value: bool,
    ) -> Result<Option<JsValue>, JsError> {
        let entry = co.loops.last().expect("pattern has its unwind region");
        debug_assert!(entry.info.cleanup.is_some_and(|region| region.slot == slot));
        if !entry.closable {
            return Ok(None);
        }
        set_loop_closable(co, false);
        let JsValue::Object(iterator) = co.hidden(&format!("%i{slot}")) else {
            return Err(JsError::type_error("pattern lost its iterator"));
        };
        let next = co.hidden(&format!("%n{slot}"));
        let value = self.destructuring_iterator_step(dom, iterator, &next, want_value)?;
        if value.is_some() {
            set_loop_closable(co, true);
        }
        Ok(value)
    }

    fn pattern_rest(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        slot: usize,
    ) -> Result<ObjectId, JsError> {
        let pinned = self.transient_roots.len();
        let result = (|| {
            let mut values = Vec::new();
            while let Some(value) = self.pattern_step(dom, co, slot, true)? {
                self.pin_value(&value);
                values.push(value);
            }
            self.create_array_from_values(&values)
        })();
        self.transient_roots.truncate(pinned);
        result
    }

    // -------------------------------------------------- abrupt control transfer

    /// Carry an abrupt completion outwards from the current position. Handlers
    /// and loops are left innermost first: a `finally` the completion reaches
    /// runs and the completion resumes at its end, and a loop being left
    /// closes its iterator. Closing a `for await` loop suspends until the
    /// `return()` result settles, so the rest of the walk resumes later through
    /// [`AfterAwait::CloseIterator`] instead of recursing.
    fn unwind(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        abrupt: Abrupt,
    ) -> Result<Flow, JsError> {
        // Abrupt expression completion discards any outstanding target
        // references. The completion value itself must stay rooted across all
        // iterator close hooks, including asynchronous close.
        co.clear_pattern_references();
        let result = self.unwind_inner(dom, co, abrupt);
        if !matches!(result, Ok(Flow::Suspend(CoStep::Await(_)))) {
            co.clear_hidden("%abrupt");
        }
        result
    }

    fn unwind_inner(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        mut abrupt: Abrupt,
    ) -> Result<Flow, JsError> {
        loop {
            co.root_abrupt(&abrupt);
            if let Abrupt::Throw(error) = &abrupt
                && error.kind() == JsErrorKind::ResourceLimit
            {
                return Err(error.clone());
            }
            if let Abrupt::Goto(pc) = abrupt {
                co.pc = pc;
                return Ok(Flow::Next);
            }
            // A `break`/`continue` stays inside its target loop: loops above the
            // target are left, and so are handlers entered inside the target.
            let jump = match &abrupt {
                Abrupt::Jump { label, is_continue } => {
                    match Self::jump_target(co, label.as_deref(), *is_continue) {
                        Ok(index) => Some((index, *is_continue)),
                        Err(error) => {
                            abrupt = Abrupt::Throw(error);
                            continue;
                        }
                    }
                }
                _ => None,
            };
            let (loop_floor, handler_floor) = match jump {
                Some((index, _)) => (index + 1, co.loops[index].handler_depth),
                None => (0, 0),
            };
            // A handler entered after the innermost loop is the next thing out.
            if co.handlers.len() > handler_floor
                && co
                    .handlers
                    .last()
                    .is_some_and(|handler| handler.loop_depth >= co.loops.len())
                && let Some(handler) = co.handlers.pop()
            {
                match &abrupt {
                    Abrupt::Throw(error) => {
                        let value = self.error_to_thrown_value(error)?;
                        self.environment.truncate(handler.scope_depth);
                        if let Some(catch_pc) = handler.catch_pc {
                            co.set_hidden(&format!("%e{}", handler.slot), value);
                            if handler.finally_pc.is_some() {
                                co.handlers.push(Handler {
                                    catch_pc: None,
                                    ..handler.clone()
                                });
                            }
                            co.pc = catch_pc;
                            return Ok(Flow::Next);
                        }
                        if let Some(finally_pc) = handler.finally_pc {
                            co.set_pending(handler.slot, Pending::Throw(value));
                            co.pc = finally_pc;
                            return Ok(Flow::Next);
                        }
                    }
                    Abrupt::Return(value) => {
                        if let Some(finally_pc) = handler.finally_pc {
                            self.environment.truncate(handler.scope_depth);
                            co.set_pending(handler.slot, Pending::Return(value.clone()));
                            co.pc = finally_pc;
                            return Ok(Flow::Next);
                        }
                    }
                    Abrupt::Jump { label, is_continue } => {
                        if let Some(finally_pc) = handler.finally_pc {
                            self.environment.truncate(handler.scope_depth);
                            co.set_pending(
                                handler.slot,
                                Pending::Jump {
                                    is_continue: *is_continue,
                                    label: label.clone(),
                                },
                            );
                            co.pc = finally_pc;
                            return Ok(Flow::Next);
                        }
                    }
                    // A resolved jump has no handlers above its loop left.
                    Abrupt::Goto(_) => {}
                }
                continue;
            }
            if co.loops.len() > loop_floor {
                let Some(entry) = co.loops.pop() else {
                    continue;
                };
                self.environment.truncate(entry.scope_depth);
                co.clear_for_in_cursor(entry.info.for_in_slot);
                if let Some(close) = entry.info.iterator
                    && entry.closable
                    && let Some(flow) = self.close_left_iterator(dom, co, close, &mut abrupt)
                {
                    return Ok(flow);
                }
                if let Some(region) = entry.info.cleanup {
                    self.leave_class_key_region(co, region);
                    co.clear_temporary_region(region, true);
                }
                continue;
            }
            // Nothing is left above the floor.
            match (abrupt, jump) {
                (Abrupt::Return(value), _) => return Ok(Flow::Done(value)),
                (Abrupt::Throw(error), _) => return Err(error),
                (Abrupt::Goto(pc), _) => {
                    co.pc = pc;
                    return Ok(Flow::Next);
                }
                (Abrupt::Jump { .. }, Some((index, true))) => {
                    // `continue`: the target loop stays entered.
                    let entry = &co.loops[index];
                    self.environment.truncate(entry.scope_depth);
                    let continue_pc = entry.info.continue_pc.unwrap_or(co.pc + 1);
                    abrupt = Abrupt::Goto(continue_pc);
                }
                (Abrupt::Jump { .. }, Some((_, false))) => {
                    // `break`: the target loop is left too, and closes as well.
                    let Some(entry) = co.loops.pop() else {
                        return Err(JsError::syntax("no enclosing loop for break", 0));
                    };
                    self.environment.truncate(entry.scope_depth);
                    co.clear_for_in_cursor(entry.info.for_in_slot);
                    abrupt = Abrupt::Goto(entry.info.break_pc);
                    if let Some(close) = entry.info.iterator
                        && entry.closable
                        && let Some(flow) = self.close_left_iterator(dom, co, close, &mut abrupt)
                    {
                        return Ok(flow);
                    }
                    if let Some(region) = entry.info.cleanup {
                        self.leave_class_key_region(co, region);
                        co.clear_temporary_region(region, true);
                    }
                }
                (Abrupt::Jump { .. }, None) => {
                    return Err(JsError::syntax("no enclosing target for break/continue", 0));
                }
            }
        }
    }

    /// `return value` from inside the body, running enclosing `finally` blocks.
    fn do_return(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        value: JsValue,
    ) -> Result<Flow, JsError> {
        self.unwind(dom, co, Abrupt::Return(value))
    }

    /// `break` / `continue`, optionally to a label, running enclosing `finally`
    /// blocks on the way out.
    fn do_jump(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        label: Option<&str>,
        is_continue: bool,
    ) -> Result<Flow, JsError> {
        self.unwind(
            dom,
            co,
            Abrupt::Jump {
                label: label.map(Rc::from),
                is_continue,
            },
        )
    }

    /// The index of the loop a `break`/`continue` targets: the innermost one the
    /// label names, or the innermost one that accepts the statement.
    fn jump_target(
        co: &Coroutine,
        label: Option<&str>,
        is_continue: bool,
    ) -> Result<usize, JsError> {
        co.loops
            .iter()
            .rposition(|entry| match label {
                Some(label) => entry
                    .info
                    .labels
                    .iter()
                    .any(|candidate| &**candidate == label),
                None if is_continue => entry.info.continue_pc.is_some(),
                None => entry.info.unlabeled_break,
            })
            .ok_or_else(|| JsError::syntax("no enclosing target for break/continue", 0))
    }

    /// Close the iterator of a loop that `abrupt` is leaving. An error from
    /// closing replaces a non-throw completion; a throw in flight keeps its own
    /// error (ECMA-262 7.4.11 `IteratorClose`). For `for await`, the `return()`
    /// result is awaited, so `Some(flow)` suspends the coroutine with `abrupt`
    /// parked in [`AfterAwait::CloseIterator`].
    fn close_left_iterator(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        close: IteratorClose,
        abrupt: &mut Abrupt,
    ) -> Option<Flow> {
        let outcome = if close.is_async {
            match self.start_async_close(dom, co, close.slot) {
                Ok(Some(result)) => {
                    co.after_await = Some(AfterAwait::CloseIterator(abrupt.clone()));
                    return Some(Flow::Suspend(CoStep::Await(result)));
                }
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            }
        } else {
            self.close_iterator(dom, co, close.slot)
        };
        if let Err(error) = outcome
            && !matches!(abrupt, Abrupt::Throw(_))
        {
            *abrupt = Abrupt::Throw(error);
        }
        None
    }

    /// The call half of `AsyncIteratorClose`: call the iterator's `return` and
    /// hand back its result for the caller to await. `None` when there is none.
    fn start_async_close(
        &mut self,
        dom: &mut Dom,
        co: &Coroutine,
        slot: usize,
    ) -> Result<Option<JsValue>, JsError> {
        let JsValue::Object(iterator) = co.hidden(&format!("%i{slot}")) else {
            return Ok(None);
        };
        match self.get_member(dom, iterator, "return")? {
            JsValue::Undefined | JsValue::Null => Ok(None),
            JsValue::Object(method) if Self::is_callable_object(method, &self.realm) => {
                let result = self.call_with_this(dom, method, &[], JsValue::Object(iterator))?;
                Ok(Some(result))
            }
            _ => Err(JsError::type_error("iterator return is not callable")),
        }
    }

    /// `IteratorClose` for a `for…of` loop being left abruptly.
    fn close_iterator(
        &mut self,
        dom: &mut Dom,
        co: &Coroutine,
        slot: usize,
    ) -> Result<(), JsError> {
        let JsValue::Object(iterator) = co.hidden(&format!("%i{slot}")) else {
            return Ok(());
        };
        self.close_iterator_object(dom, iterator)
    }

    pub(super) fn close_iterator_object(
        &mut self,
        dom: &mut Dom,
        iterator: ObjectId,
    ) -> Result<(), JsError> {
        // IteratorClose for a normal, break or return completion (ECMA-262 7.4.11):
        // GetMethod(iterator, "return") throws for a non-callable method, and the
        // result of a called `return` must be an object.
        let Some(method) = self.get_method(dom, iterator, "return")? else {
            return Ok(());
        };
        let result = self.call_with_this(dom, method, &[], JsValue::Object(iterator))?;
        if matches!(result, JsValue::Object(_)) {
            Ok(())
        } else {
            Err(JsError::type_error(
                "iterator return() must produce an object",
            ))
        }
    }

    // ------------------------------------------------------------------ yield*

    /// The actual iterator record for yield* and coroutine for-of, including
    /// the intrinsic lazy code-point String iterator or a user override.
    pub(super) fn delegate_iterator(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<(ObjectId, ObjectId), JsError> {
        match self.get_iterator(dom, value)? {
            Some(pair) => Ok(pair),
            None => Err(JsError::type_error(format!(
                "{} is not iterable",
                value.to_js_string()
            ))),
        }
    }

    fn delegate_step(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        resume: Resume,
        target: &str,
    ) -> Result<Flow, JsError> {
        let (JsValue::Object(iterator), JsValue::Object(next)) =
            (co.hidden("%di"), co.hidden("%dn"))
        else {
            return Err(JsError::type_error("yield* lost its iterator"));
        };
        let (result, is_return) = match resume {
            Resume::Next(value) => (
                self.call_with_this(dom, next, &[value], JsValue::Object(iterator))?,
                false,
            ),
            Resume::Throw(value) => {
                let Some(method) = self.get_method(dom, iterator, "throw")? else {
                    // Missing throw closes with a normal completion. An abrupt
                    // return getter/call (or non-object result) takes precedence.
                    self.close_iterator_object(dom, iterator)?;
                    return Err(JsError::type_error(
                        "the iterator does not provide a 'throw' method",
                    ));
                };
                (
                    self.call_with_this(dom, method, &[value], JsValue::Object(iterator))?,
                    false,
                )
            }
            Resume::Return(value) => match self.get_method(dom, iterator, "return")? {
                Some(method) => (
                    self.call_with_this(dom, method, &[value], JsValue::Object(iterator))?,
                    true,
                ),
                None => return self.do_return(dom, co, value),
            },
        };
        let JsValue::Object(result) = result else {
            return Err(JsError::type_error("iterator result is not an object"));
        };
        self.with_transient_roots(&[result], |this| {
            // IteratorComplete precedes IteratorValue; when done is false,
            // GeneratorYield receives the original result unchanged. In
            // particular, value may be a getter which must not be read here,
            // and done need not be a boolean or present as an own property.
            if !this.get_member(dom, result, "done")?.is_truthy() {
                return Ok(Flow::Suspend(CoStep::YieldDelegateResult(result)));
            }
            let value = this.get_member(dom, result, "value")?;
            if is_return {
                return this.do_return(dom, co, value);
            }
            co.set_hidden(target, value);
            co.pc += 1;
            Ok(Flow::Next)
        })
    }

    /// One step of an async `yield*` (ECMA-262 15.5.5 steps 7-8 in an async
    /// generator): call the inner iterator for `resume`, then await what it
    /// returns. The result is handled by [`Self::delegate_result`] once settled.
    fn async_delegate_step(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        resume: Resume,
    ) -> Result<Flow, JsError> {
        let (JsValue::Object(iterator), JsValue::Object(next)) =
            (co.hidden("%di"), co.hidden("%dn"))
        else {
            return Err(JsError::type_error("yield* lost its iterator"));
        };
        match resume {
            Resume::Next(value) => {
                let result = self.call_with_this(dom, next, &[value], JsValue::Object(iterator))?;
                Ok(await_delegate_result(co, result, false))
            }
            Resume::Throw(value) => match self.get_method(dom, iterator, "throw")? {
                Some(method) => {
                    let result =
                        self.call_with_this(dom, method, &[value], JsValue::Object(iterator))?;
                    Ok(await_delegate_result(co, result, false))
                }
                // Without `throw`, AsyncIteratorClose awaits `return()` before
                // the protocol violation is thrown (step 7.b.iii).
                None => match self.get_method(dom, iterator, "return")? {
                    Some(method) => {
                        let result =
                            self.call_with_this(dom, method, &[], JsValue::Object(iterator))?;
                        co.after_await = Some(AfterAwait::MissingThrow);
                        Ok(Flow::Suspend(CoStep::Await(result)))
                    }
                    None => Err(JsError::type_error(
                        "the iterator does not provide a 'throw' method",
                    )),
                },
            },
            Resume::Return(value) => {
                if let Some(method) = self.get_method(dom, iterator, "return")? {
                    let result =
                        self.call_with_this(dom, method, &[value], JsValue::Object(iterator))?;
                    Ok(await_delegate_result(co, result, true))
                } else {
                    // Without `return`, the value is awaited and then returned
                    // (step 7.c.iii).
                    co.after_await = Some(AfterAwait::ReturnAwaited);
                    Ok(Flow::Suspend(CoStep::Await(value)))
                }
            }
        }
    }

    /// Handle the settled inner result of an async `yield*` (ECMA-262 15.5.5
    /// steps 8.a.iii-x): a done result ends the `yield*` with its value (or
    /// returns it from the body for `return`), and any other result is
    /// yielded from the generator with the `yield*` still suspended on it.
    fn delegate_result(
        &mut self,
        dom: &mut Dom,
        co: &mut Coroutine,
        result: &JsValue,
        is_return: bool,
    ) -> Result<Flow, JsError> {
        let JsValue::Object(result) = *result else {
            return Err(JsError::type_error("iterator result is not an object"));
        };
        let done = self.get_member(dom, result, "done")?.is_truthy();
        let value = self.get_member(dom, result, "value")?;
        if !done {
            return Ok(Flow::Suspend(CoStep::Yield(value)));
        }
        if is_return {
            return self.do_return(dom, co, value);
        }
        let target = delegate_target(co)?;
        co.set_hidden(&target, value);
        co.pc += 1;
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod for_in_cleanup_tests {
    use super::*;
    use render_html::parse_document;

    #[test]
    fn finishing_suspended_for_in_releases_current_object_and_temporary_key() {
        let mut dom = parse_document("<!doctype html><p></p>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                "var key;function* g(){for(key in {a:1,b:2})yield key}var it=g();it.next();",
            )
            .expect("suspends");
        let (id, slot, temp) = runtime
            .coroutines
            .iter()
            .enumerate()
            .find_map(|(id, coroutine)| {
                let (slot, state) = coroutine.as_ref()?.for_in_cursors.first_key_value()?;
                Some((
                    id,
                    *slot,
                    state.temporary.clone().expect("assignment-head register"),
                ))
            })
            .expect("suspended for-in cursor");
        let before = runtime.coroutines[id].as_ref().expect("coroutine");
        assert!(matches!(
            before.hidden(&format!("%in{slot}")),
            JsValue::Object(_)
        ));
        assert_eq!(before.hidden(&temp).to_js_string().to_lossy(), "a");
        runtime.finish_coroutine(id);
        let after = runtime.coroutines[id]
            .as_ref()
            .expect("completed coroutine");
        assert!(after.for_in_cursors.is_empty());
        assert!(matches!(
            after.hidden(&format!("%in{slot}")),
            JsValue::Undefined
        ));
        assert!(matches!(after.hidden(&temp), JsValue::Undefined));
    }
}
