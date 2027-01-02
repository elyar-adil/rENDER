//! Generator and async function bodies, compiled to a flat instruction list.
//!
//! A tree-walking evaluator keeps its place on the Rust call stack, so it
//! cannot stop in the middle of a function and continue later. Rather than
//! thread resumability through the whole evaluator, a function whose body
//! contains `yield` or `await` is compiled once into instructions with an
//! explicit program counter. Everything that cannot suspend still runs on the
//! ordinary evaluator: a statement with no suspension point inside it becomes a
//! single [`Instr::Exec`]. Only the spine from the function body down to each
//! `yield`/`await` is flattened into jumps, scope pushes, loop entries and
//! `try` handlers, and that spine is what [`super::coroutine_run`] drives.
//!
//! Expressions are the other half. `a + await b` cannot be a single
//! instruction, so [`Compiler::explode`] rewrites an expression with a
//! suspension point inside into instructions that compute the pieces into
//! hidden `%t…` bindings first, in the original evaluation order, and returns
//! the suspension-free expression that combines them.

use crate::JsError;
use crate::JsValue;
use crate::parser::{
    BinaryOp, BindingPattern, BindingTarget, CatchClause, ClassElement, Expr, ObjectProperty,
    PropertyKey, SourceSpan, Statement, UnaryOp, VariableKind,
};
use std::rc::Rc;

/// What a [`Instr::Suspend`] waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SuspendKind {
    Yield,
    /// `yield` in an async generator: the operand was already awaited, and a
    /// `return` resumption awaits its value before unwinding (ECMA-262 27.6.3.8).
    AsyncYield,
    YieldDelegate,
    /// `yield*` in an async generator: the inner iterator is driven with the
    /// async iterator protocol, awaiting each inner result (ECMA-262 15.5.5).
    AsyncYieldDelegate,
    Await,
}

/// Where a `break`/`continue` can land, recorded when its loop is entered.
#[derive(Debug)]
pub(super) struct LoopInfo {
    pub(super) labels: Vec<Rc<str>>,
    pub(super) break_pc: usize,
    /// `None` for a `switch` or a labeled block, which `continue` skips over.
    pub(super) continue_pc: Option<usize>,
    /// Whether an unlabeled `break` stops here (loops and `switch`, not
    /// labeled blocks).
    pub(super) unlabeled_break: bool,
    /// The iterator a `for…of` must close when the loop is left abruptly.
    pub(super) iterator: Option<IteratorClose>,
    /// Internal for-in cursor to discard on any loop exit.
    pub(super) for_in_slot: Option<usize>,
    pub(super) cleanup: Option<CleanupRegion>,
}

/// An iterator held in a hidden binding that a loop closes on abrupt exit.
#[derive(Debug, Clone, Copy)]
pub(super) struct IteratorClose {
    /// Slot whose `%i…` binding holds the iterator.
    pub(super) slot: usize,
    /// `for await`: the `return` result is awaited (ECMA-262 7.4.13).
    pub(super) is_async: bool,
}

/// A temporary-register cleanup region, with or without an iterator.
#[derive(Debug, Clone, Copy)]
pub(super) struct CleanupRegion {
    pub(super) slot: usize,
    pub(super) temps: HiddenTemps,
}

/// Static hidden register lifetime of a resumable region.
#[derive(Debug, Clone, Copy)]
pub(super) struct HiddenTemps {
    pub(super) first: usize,
    pub(super) end: usize,
    /// The normal expression result is retained only on successful exit.
    pub(super) result: Option<usize>,
}

/// Hidden binding that receives the pending `next()` result of a `for await`.
pub(super) fn next_result_name(slot: usize) -> String {
    format!("%f{slot}")
}

/// Hidden binding that receives the awaited `next()` result of a `for await`.
pub(super) fn awaited_result_name(slot: usize) -> String {
    format!("%g{slot}")
}

/// How a `for…in`/`for…of` head binds each value.
#[derive(Debug)]
pub(super) struct LoopBinding {
    pub(super) kind: VariableKind,
    pub(super) name: String,
    /// A compiler-owned register used by an assignment head, not a JS binding.
    pub(super) temporary: bool,
}

/// A class definition whose heritage or computed property name suspends.
/// Key expressions are resolved in the original private scope and converted
/// before any later key is evaluated.
#[derive(Debug)]
pub(super) struct ResumableClass {
    pub(super) binding: Option<Rc<str>>,
    pub(super) function_name: Option<Rc<str>>,
    pub(super) slot: usize,
    pub(super) elements: Rc<Vec<ClassElement>>,
    pub(super) source: Rc<SourceSpan>,
}

#[derive(Clone, Debug)]
pub(super) enum Instr {
    /// Run a statement that contains no suspension point.
    Exec(Rc<Statement>),
    /// Evaluate an expression for its effects.
    Eval(Rc<Expr>),
    /// Store an expression's value in a hidden function-scope binding.
    SetTemp(Rc<str>, Rc<Expr>),
    /// Drop the discarded result of a resumable assignment statement.
    DropTemp(Rc<str>),
    /// A default initializer for a named destructuring target.
    SetTempNamed {
        target: Rc<str>,
        expression: Rc<Expr>,
        name: Rc<str>,
    },
    /// Enter the normal class-name TDZ scope before evaluating its heritage.
    ClassOpen {
        binding: Option<Rc<str>>,
        info: Rc<LoopInfo>,
    },
    /// Validate heritage and establish the real private scope before evaluating
    /// even the first computed key.
    ClassPrepare {
        slot: usize,
        heritage: Option<Rc<Expr>>,
        elements: Rc<Vec<ClassElement>>,
    },
    /// Convert an actual computed key exactly once, at its evaluation site.
    ClassKey {
        target: Rc<str>,
        expression: Rc<Expr>,
    },
    /// Complete the normal class definition and leave its temporary region.
    ClassFinish {
        class: Rc<ResumableClass>,
        target: Rc<str>,
    },
    /// Begin a real, synchronous iterator region for an array assignment.
    PatternOpen {
        source: Rc<Expr>,
        info: Rc<LoopInfo>,
    },
    /// Step once. An elision does not read the result's value property.
    PatternStep {
        slot: usize,
        target: Option<Rc<str>>,
    },
    /// Drain the remaining iterator into the rest element's real array.
    PatternRest {
        slot: usize,
        target: Rc<str>,
    },
    /// Object assignment performs `RequireObjectCoercible` before any keys.
    ObjectPatternOpen {
        source: Rc<Expr>,
        info: Rc<LoopInfo>,
    },
    /// Resolve the selected property name before evaluating its target.
    ObjectPatternKey {
        slot: usize,
        key: PropertyKey,
    },
    ObjectPatternGet {
        slot: usize,
        target: Rc<str>,
    },
    ObjectPatternRest {
        slot: usize,
        target: Rc<str>,
    },
    /// Normal completion closes an unfinished pattern iterator exactly once.
    PatternFinish {
        slot: usize,
    },
    /// Preserve the actual reference before taking the element's value.
    CapturePatternReference {
        slot: usize,
        target: Rc<Expr>,
    },
    /// `PutValue` through that reference after any initializer has resumed.
    AssignPatternReference {
        slot: usize,
        value: Rc<Expr>,
    },
    Suspend {
        kind: SuspendKind,
        argument: Option<Rc<Expr>>,
        /// Hidden binding that receives the value the coroutine is resumed with.
        target: Rc<str>,
    },
    Jump(usize),
    JumpIfFalse(Rc<Expr>, usize),
    JumpIfTrue(Rc<Expr>, usize),
    /// Optional chaining uses the actual Null/Undefined types, not truthiness
    /// or Annex B's loose-equality special case.
    JumpIfNullish(Rc<Expr>, usize),
    /// Resolve a call reference (including its getter and receiver) before
    /// evaluating arguments, and keep both alive in the call environment.
    PrepareCallReference {
        expression: Rc<Expr>,
        value: Rc<str>,
        receiver: Rc<str>,
    },
    BeginCallArguments(Rc<str>),
    CaptureCallArgument {
        list: Rc<str>,
        expression: Rc<Expr>,
    },
    InvokePreparedCall {
        value: Rc<str>,
        receiver: Rc<str>,
        arguments: Rc<str>,
        target: Rc<str>,
        direct_eval: bool,
        strict: bool,
    },
    /// Push a block scope and create its lexical declarations.
    PushScope(Rc<Vec<Statement>>),
    PushWith(Rc<Expr>),
    PopScope,
    EnterLoop(Rc<LoopInfo>),
    ExitLoop,
    Break(Option<Rc<str>>),
    Continue(Option<Rc<str>>),
    Return(Option<Rc<Expr>>),
    ForOfInit {
        iterable: Rc<Expr>,
        slot: usize,
        binding: Rc<LoopBinding>,
        /// `for await`: iterate with `@@asyncIterator`, falling back to a sync
        /// iterator wrapped by `CreateAsyncFromSyncIterator`.
        is_await: bool,
    },
    ForOfNext {
        slot: usize,
        binding: Rc<LoopBinding>,
        done_pc: usize,
    },
    /// Call `next()` for a `for await` step; the Await that follows takes the
    /// result (in [`next_result_name`]).
    ForAwaitCall {
        slot: usize,
    },
    /// Read the awaited step result of a `for await`: leave the loop when it is
    /// done, otherwise bind its value.
    ForAwaitBind {
        slot: usize,
        binding: Rc<LoopBinding>,
        done_pc: usize,
    },
    ForInInit {
        iterable: Rc<Expr>,
        slot: usize,
        binding: Rc<LoopBinding>,
    },
    ForInNext {
        slot: usize,
        binding: Rc<LoopBinding>,
        done_pc: usize,
    },
    /// Give a `for (let …;;)` loop a fresh copy of its scope for the next
    /// iteration, so closures made in the previous one keep their own values.
    CopyScope,
    TryEnter {
        catch_pc: Option<usize>,
        finally_pc: Option<usize>,
        slot: usize,
    },
    /// The `try` block finished normally.
    TryExit {
        finally_pc: Option<usize>,
        after_pc: usize,
        slot: usize,
    },
    CatchBind {
        parameter: BindingTarget,
        slot: usize,
    },
    /// The `catch` block finished normally.
    CatchExit {
        finally_pc: Option<usize>,
        after_pc: usize,
        slot: usize,
    },
    /// The end of a `finally` block: carry on with whatever was pending.
    FinallyEnd {
        slot: usize,
    },
    /// Dispose the resources of the innermost scope, last declared first, as
    /// the scope is left with the pending completion of `slot`. An `await using`
    /// resource suspends until its disposal settles. Used by the disposal
    /// region [`Compiler::open_dispose_region`] opens.
    DisposeScope {
        slot: usize,
    },
}

/// A compiled coroutine body.
#[derive(Debug, Default)]
pub(super) struct CoroutineCode {
    pub(super) instrs: Vec<Instr>,
}

/// A disposal region under construction (see [`Compiler::open_dispose_region`]).
#[derive(Clone, Copy)]
struct DisposeRegion {
    /// Index of the placeholder that becomes the region's `TryEnter`.
    enter: usize,
    /// Pending-completion slot the region's disposal handler uses.
    slot: usize,
}

/// Whether a statement list declares `using` or `await using` bindings directly,
/// which makes the list a scope that disposes them.
fn declares_using(statements: &[Statement]) -> bool {
    statements.iter().any(|statement| {
        matches!(
            statement,
            Statement::Variable { kind, .. } | Statement::VariableList { kind, .. }
                if kind.is_disposable()
        )
    })
}

/// Name of the hidden binding for expression temporary `index`.
pub(super) fn temp_name(index: usize) -> String {
    format!("%t{index}")
}

fn is_hidden(expression: &Expr) -> bool {
    matches!(expression, Expr::Identifier(name) if name.starts_with('%'))
}

// ---------------------------------------------------------------- analysis

pub(super) fn statements_have_suspend(statements: &[Statement]) -> bool {
    statements.iter().any(statement_has_suspend)
}

pub(super) fn statement_has_suspend(statement: &Statement) -> bool {
    match statement {
        // `await using` disposes its value with an await when its scope is left
        // (ECMA-262 14.3.3.1), so the scope must run as a coroutine.
        Statement::Variable { kind, value, .. } => {
            *kind == VariableKind::AwaitUsing || value.as_ref().is_some_and(expr_has_suspend)
        }
        Statement::VariableList {
            kind, declarations, ..
        } => {
            *kind == VariableKind::AwaitUsing
                || declarations.iter().any(|(target, value)| {
                    value.as_ref().is_some_and(expr_has_suspend) || target_has_suspend(target)
                })
        }
        Statement::Function { .. }
        | Statement::Break(_)
        | Statement::Continue(_)
        | Statement::ParameterDefault { .. }
        | Statement::ParameterPattern { .. } => false,
        Statement::Class {
            super_class,
            elements,
            ..
        } => {
            super_class.as_deref().is_some_and(expr_has_suspend) || elements_have_suspend(elements)
        }
        Statement::Return(value) => value.as_ref().is_some_and(expr_has_suspend),
        Statement::Throw(value) | Statement::Expression(value) => expr_has_suspend(value),
        Statement::Try {
            body,
            catch,
            finally,
            ..
        } => {
            statements_have_suspend(body)
                || catch
                    .as_ref()
                    .is_some_and(|catch| statements_have_suspend(&catch.body))
                || finally.as_deref().is_some_and(statements_have_suspend)
        }
        Statement::If {
            condition,
            consequent,
            alternate,
            ..
        } => {
            expr_has_suspend(condition)
                || statement_has_suspend(consequent)
                || alternate.as_deref().is_some_and(statement_has_suspend)
        }
        Statement::Switch {
            expression, cases, ..
        } => {
            expr_has_suspend(expression)
                || cases.iter().any(|(tests, body)| {
                    tests.iter().any(expr_has_suspend) || statements_have_suspend(body)
                })
        }
        Statement::With { object, body, .. } => {
            expr_has_suspend(object) || statement_has_suspend(body)
        }
        Statement::While {
            condition, body, ..
        } => expr_has_suspend(condition) || statement_has_suspend(body),
        Statement::DoWhile {
            condition, body, ..
        } => expr_has_suspend(condition) || statement_has_suspend(body),
        Statement::For {
            initializer,
            condition,
            update,
            body,
            ..
        } => {
            initializer.as_deref().is_some_and(statement_has_suspend)
                || condition.as_ref().is_some_and(expr_has_suspend)
                || update.as_ref().is_some_and(expr_has_suspend)
                || statement_has_suspend(body)
        }
        // `for await`, and an `await using` binding disposed at each iteration's end.
        Statement::ForOf { is_await: true, .. }
        | Statement::ForOf {
            kind: VariableKind::AwaitUsing,
            ..
        } => true,
        Statement::ForIn {
            iterable,
            head_assignment,
            body,
            ..
        }
        | Statement::ForOf {
            iterable,
            head_assignment,
            body,
            ..
        } => {
            expr_has_suspend(iterable)
                || head_assignment.as_deref().is_some_and(expr_has_suspend)
                || statement_has_suspend(body)
        }
        Statement::ForInExpr {
            target,
            iterable,
            body,
            ..
        } => expr_has_suspend(target) || expr_has_suspend(iterable) || statement_has_suspend(body),
        Statement::Labeled { body, .. } => statement_has_suspend(body),
        Statement::Block(statements) => statements_have_suspend(statements),
    }
}

fn target_has_suspend(target: &BindingTarget) -> bool {
    match target {
        BindingTarget::Name(_) => false,
        BindingTarget::Pattern(pattern) => pattern_has_suspend(pattern),
    }
}

fn pattern_has_suspend(pattern: &BindingPattern) -> bool {
    match pattern {
        BindingPattern::Identifier(_) => false,
        BindingPattern::Object { properties, rest } => {
            properties.iter().any(|(key, pattern)| {
                matches!(key, PropertyKey::Computed(expression) if expr_has_suspend(expression))
                    || pattern_has_suspend(pattern)
            }) || rest.as_deref().is_some_and(pattern_has_suspend)
        }
        BindingPattern::Array { elements, rest } => {
            elements.iter().flatten().any(pattern_has_suspend)
                || rest.as_deref().is_some_and(pattern_has_suspend)
        }
        BindingPattern::Default { pattern, value } => {
            pattern_has_suspend(pattern) || expr_has_suspend(value)
        }
    }
}

fn elements_have_suspend(elements: &[ClassElement]) -> bool {
    elements.iter().any(|element| {
        matches!(&element.key, PropertyKey::Computed(expression) if expr_has_suspend(expression))
    })
}

fn properties_have_suspend(properties: &[ObjectProperty]) -> bool {
    properties.iter().any(|property| {
        matches!(&property.key, PropertyKey::Computed(expression) if expr_has_suspend(expression))
            || expr_has_suspend(&property.value)
    })
}

/// Whether `expression` contains a `yield` or `await` of the function being
/// compiled. Nested functions and arrows are separate coroutines, so their
/// bodies do not count.
pub(super) fn expr_has_suspend(expression: &Expr) -> bool {
    match expression {
        Expr::Yield { .. } | Expr::Await(_) => true,
        Expr::Literal(_)
        | Expr::Elision
        | Expr::RegexLiteral { .. }
        | Expr::This
        | Expr::Identifier(_)
        | Expr::Function { .. }
        | Expr::Arrow { .. }
        | Expr::NewTarget
        | Expr::SuperMember { .. } => false,
        Expr::Class {
            super_class,
            elements,
            ..
        } => {
            super_class.as_deref().is_some_and(expr_has_suspend) || elements_have_suspend(elements)
        }
        Expr::SuperComputedMember { property, .. } => expr_has_suspend(property),
        Expr::SuperCall { arguments, .. } => arguments.iter().any(expr_has_suspend),
        Expr::PrivateMember { object, .. } | Expr::PrivateIn { object, .. } => {
            expr_has_suspend(object)
        }
        Expr::Object { properties, .. } => properties_have_suspend(properties),
        Expr::Array { elements, .. } | Expr::Sequence(elements) => {
            elements.iter().any(expr_has_suspend)
        }
        Expr::Spread(inner) | Expr::OptionalChain(inner) | Expr::OptionalGuard(inner) => {
            expr_has_suspend(inner)
        }
        Expr::Unary { operand, .. } => expr_has_suspend(operand),
        Expr::Binary { left, right, .. } => expr_has_suspend(left) || expr_has_suspend(right),
        Expr::Conditional {
            condition,
            consequent,
            alternate,
            ..
        } => {
            expr_has_suspend(condition)
                || expr_has_suspend(consequent)
                || expr_has_suspend(alternate)
        }
        Expr::Update { target, .. } => expr_has_suspend(target),
        Expr::Member { object, .. } => expr_has_suspend(object),
        Expr::ComputedMember {
            object, property, ..
        } => expr_has_suspend(object) || expr_has_suspend(property),
        Expr::New {
            constructor,
            arguments,
            ..
        } => expr_has_suspend(constructor) || arguments.iter().any(expr_has_suspend),
        Expr::Call {
            callee, arguments, ..
        } => expr_has_suspend(callee) || arguments.iter().any(expr_has_suspend),
        Expr::TaggedTemplate {
            tag, expressions, ..
        } => expr_has_suspend(tag) || expressions.iter().any(expr_has_suspend),
        Expr::Assignment { target, value, .. }
        | Expr::CompoundAssignment { target, value, .. }
        | Expr::LogicalAssignment { target, value, .. } => {
            expr_has_suspend(target) || expr_has_suspend(value)
        }
    }
}

// ---------------------------------------------------------------- compiler

pub(super) struct Compiler {
    instrs: Vec<Instr>,
    next_temp: usize,
    next_slot: usize,
    /// Labels waiting for the loop (or block) they were written in front of.
    pending_labels: Vec<Rc<str>>,
    /// Whether the body belongs to an async generator (`yield` and `return`
    /// await their operands).
    async_generator: bool,
}

/// ECMA-262 14.10.1: in an async generator, `return e` awaits `e`. The operand
/// is rewritten to `await e` so the ordinary suspension analysis sees it. Only
/// statements that run in this body are rewritten; nested functions and classes
/// are left alone.
fn await_returns(statements: &[Statement]) -> Vec<Statement> {
    statements.iter().map(await_return_statement).collect()
}

fn await_return_statement(statement: &Statement) -> Statement {
    let boxed = |inner: &Statement| Box::new(await_return_statement(inner));
    match statement {
        Statement::Return(Some(value)) => {
            Statement::Return(Some(Expr::Await(Box::new(value.clone()))))
        }
        Statement::Block(statements) => Statement::Block(await_returns(statements)),
        Statement::If {
            condition,
            consequent,
            alternate,
            offset,
        } => Statement::If {
            condition: condition.clone(),
            consequent: boxed(consequent),
            alternate: alternate.as_deref().map(boxed),
            offset: *offset,
        },
        Statement::While {
            condition,
            body,
            offset,
        } => Statement::While {
            condition: condition.clone(),
            body: boxed(body),
            offset: *offset,
        },
        Statement::DoWhile {
            condition,
            body,
            offset,
        } => Statement::DoWhile {
            condition: condition.clone(),
            body: boxed(body),
            offset: *offset,
        },
        Statement::For {
            initializer,
            condition,
            update,
            body,
            offset,
        } => Statement::For {
            initializer: initializer.clone(),
            condition: condition.clone(),
            update: update.clone(),
            body: boxed(body),
            offset: *offset,
        },
        Statement::ForIn {
            kind,
            name,
            head_tdz,
            head_assignment,
            iterable,
            body,
            offset,
        } => Statement::ForIn {
            kind: *kind,
            name: name.clone(),
            head_tdz: head_tdz.clone(),
            head_assignment: head_assignment.clone(),
            iterable: iterable.clone(),
            body: boxed(body),
            offset: *offset,
        },
        Statement::ForOf {
            kind,
            name,
            head_tdz,
            head_assignment,
            iterable,
            body,
            offset,
            is_await,
        } => Statement::ForOf {
            kind: *kind,
            name: name.clone(),
            head_tdz: head_tdz.clone(),
            head_assignment: head_assignment.clone(),
            iterable: iterable.clone(),
            body: boxed(body),
            offset: *offset,
            is_await: *is_await,
        },
        Statement::ForInExpr {
            target,
            iterable,
            body,
            offset,
        } => Statement::ForInExpr {
            target: target.clone(),
            iterable: iterable.clone(),
            body: boxed(body),
            offset: *offset,
        },
        Statement::Labeled {
            label,
            body,
            offset,
        } => Statement::Labeled {
            label: label.clone(),
            body: boxed(body),
            offset: *offset,
        },
        Statement::Switch {
            expression,
            cases,
            offset,
        } => Statement::Switch {
            expression: expression.clone(),
            cases: cases
                .iter()
                .map(|(tests, body)| (tests.clone(), await_returns(body)))
                .collect(),
            offset: *offset,
        },
        Statement::Try {
            body,
            catch,
            finally,
            offset,
        } => Statement::Try {
            body: await_returns(body),
            catch: catch.as_ref().map(|catch| CatchClause {
                parameter: catch.parameter.clone(),
                body: await_returns(&catch.body),
            }),
            finally: finally.as_deref().map(await_returns),
            offset: *offset,
        },
        other => other.clone(),
    }
}

fn unsupported(what: &str, offset: usize) -> JsError {
    JsError::syntax(
        format!("`await`/`yield` inside {what} is not supported"),
        offset,
    )
}

impl Compiler {
    /// Compile a function body into instructions.
    pub(super) fn compile(
        body: &[Statement],
        async_generator: bool,
    ) -> Result<CoroutineCode, JsError> {
        let mut compiler = Self {
            instrs: Vec::new(),
            next_temp: 0,
            next_slot: 0,
            pending_labels: Vec::new(),
            async_generator,
        };
        let rewritten;
        let body = if async_generator {
            rewritten = await_returns(body);
            rewritten.as_slice()
        } else {
            body
        };
        compiler.scope_body(body)?;
        Ok(CoroutineCode {
            instrs: compiler.instrs,
        })
    }

    /// Compile the statements of a scope whose scope the caller has pushed. A
    /// list that declares `using` bindings runs inside a disposal region, so the
    /// bindings are disposed however the list is left.
    fn scope_body(&mut self, statements: &[Statement]) -> Result<(), JsError> {
        let region = declares_using(statements).then(|| self.open_dispose_region());
        for statement in statements {
            self.statement(statement)?;
        }
        if let Some(region) = region {
            self.close_dispose_region(region);
        }
        Ok(())
    }

    /// Open a disposal region: the instructions emitted until
    /// [`Self::close_dispose_region`] run with the scope's `using` resources
    /// disposed however they are left. A dispose handler is entered here, so
    /// an abrupt exit (throw, `break`, `continue`, `return`) runs the disposal
    /// on its way out, as a `finally` does.
    fn open_dispose_region(&mut self) -> DisposeRegion {
        let slot = self.fresh_slot();
        // Patched to the `TryEnter` that the region's disposal handler needs.
        let enter = self.emit(Instr::Jump(0));
        DisposeRegion { enter, slot }
    }

    /// Close a disposal region at the current position. A normal exit reaches the
    /// disposal through `TryExit`, and the statements after the region continue
    /// after the disposal.
    fn close_dispose_region(&mut self, region: DisposeRegion) {
        let DisposeRegion { enter, slot } = region;
        let exit = self.emit(Instr::Jump(0));
        let dispose = self.here();
        self.emit(Instr::DisposeScope { slot });
        self.emit(Instr::FinallyEnd { slot });
        let after = self.here();
        self.instrs[enter] = Instr::TryEnter {
            catch_pc: None,
            finally_pc: Some(dispose),
            slot,
        };
        self.instrs[exit] = Instr::TryExit {
            finally_pc: Some(dispose),
            after_pc: after,
            slot,
        };
    }

    fn here(&self) -> usize {
        self.instrs.len()
    }

    fn emit(&mut self, instruction: Instr) -> usize {
        self.instrs.push(instruction);
        self.instrs.len() - 1
    }

    fn fresh_temp(&mut self) -> Rc<str> {
        let name = temp_name(self.next_temp);
        self.next_temp += 1;
        Rc::from(name)
    }

    fn fresh_slot(&mut self) -> usize {
        let slot = self.next_slot;
        self.next_slot += 1;
        slot
    }

    /// Point a previously emitted jump-like instruction at `target`.
    fn patch(&mut self, at: usize, target: usize) {
        match &mut self.instrs[at] {
            Instr::Jump(destination)
            | Instr::JumpIfFalse(_, destination)
            | Instr::JumpIfTrue(_, destination)
            | Instr::JumpIfNullish(_, destination) => *destination = target,
            other => unreachable!("patching a non-jump instruction: {other:?}"),
        }
    }

    // ------------------------------------------------------------ statements

    fn statement(&mut self, statement: &Statement) -> Result<(), JsError> {
        if !statement_has_suspend(statement) {
            match statement {
                Statement::Break(label) => {
                    self.emit(Instr::Break(label.as_deref().map(Rc::from)));
                }
                Statement::Continue(label) => {
                    self.emit(Instr::Continue(label.as_deref().map(Rc::from)));
                }
                _ => {
                    self.pending_labels.clear();
                    self.emit(Instr::Exec(Rc::new(statement.clone())));
                }
            }
            return Ok(());
        }
        match statement {
            Statement::Expression(expression) => {
                let residual = self.explode(expression)?;
                if !is_hidden(&residual) {
                    self.emit(Instr::Eval(Rc::new(residual)));
                } else if matches!(expression, Expr::Assignment { target, .. }
                    if matches!(target.as_ref(), Expr::Array { .. } | Expr::Object { .. }) && expr_has_suspend(target))
                    && let Expr::Identifier(name) = residual
                {
                    self.emit(Instr::DropTemp(Rc::from(name)));
                }
            }
            Statement::Variable {
                kind,
                name,
                value,
                offset,
            } => {
                let value = match value {
                    Some(value) => Some(self.explode_named(value, name)?),
                    None => None,
                };
                self.emit(Instr::Exec(Rc::new(Statement::Variable {
                    kind: *kind,
                    name: name.clone(),
                    value,
                    offset: *offset,
                })));
            }
            Statement::VariableList {
                kind,
                declarations,
                offset,
            } => {
                for (target, value) in declarations {
                    if target_has_suspend(target) {
                        let (BindingTarget::Pattern(pattern), Some(initializer)) = (target, value)
                        else {
                            return Err(unsupported(
                                "a destructuring default without an initializer",
                                *offset,
                            ));
                        };
                        // Declaration initialization is not an assignment to a
                        // synthesized reference: it must initialize lexical
                        // bindings (including TDZ/const) in source order.
                        let value = self.explode(initializer)?;
                        let value = self.spill(value);
                        self.binding_pattern(pattern, value.clone(), *kind, *offset)?;
                        if let Expr::Identifier(name) = value {
                            self.emit(Instr::DropTemp(Rc::from(name)));
                        }
                        continue;
                    }
                    let value = match (target, value) {
                        (BindingTarget::Name(name), Some(value)) => {
                            Some(self.explode_named(value, name)?)
                        }
                        (_, Some(value)) => Some(self.explode(value)?),
                        (_, None) => None,
                    };
                    self.emit(Instr::Exec(Rc::new(Statement::VariableList {
                        kind: *kind,
                        declarations: vec![(target.clone(), value)],
                        offset: *offset,
                    })));
                }
            }
            Statement::Return(value) => {
                let value = match value {
                    Some(value) => Some(Rc::new(self.explode(value)?)),
                    None => None,
                };
                self.emit(Instr::Return(value));
            }
            Statement::Throw(value) => {
                let residual = self.explode(value)?;
                self.emit(Instr::Exec(Rc::new(Statement::Throw(residual))));
            }
            Statement::Block(statements) => {
                self.emit(Instr::PushScope(Rc::new(statements.clone())));
                self.scope_body(statements)?;
                self.emit(Instr::PopScope);
            }
            Statement::If {
                condition,
                consequent,
                alternate,
                offset,
            } => {
                let condition = self.explode(condition)?;
                let branches_suspend = statement_has_suspend(consequent)
                    || alternate.as_deref().is_some_and(statement_has_suspend);
                if !branches_suspend {
                    self.emit(Instr::Exec(Rc::new(Statement::If {
                        condition,
                        consequent: consequent.clone(),
                        alternate: alternate.clone(),
                        offset: *offset,
                    })));
                    return Ok(());
                }
                let to_else = self.emit(Instr::JumpIfFalse(Rc::new(condition), 0));
                self.statement(consequent)?;
                if let Some(alternate) = alternate {
                    let to_end = self.emit(Instr::Jump(0));
                    let else_pc = self.here();
                    self.patch(to_else, else_pc);
                    self.statement(alternate)?;
                    let end = self.here();
                    self.patch(to_end, end);
                } else {
                    let end = self.here();
                    self.patch(to_else, end);
                }
            }
            Statement::While {
                condition, body, ..
            } => {
                let labels = std::mem::take(&mut self.pending_labels);
                let enter = self.emit(Instr::Jump(0));
                let test = self.here();
                let condition = self.explode(condition)?;
                let to_exit = self.emit(Instr::JumpIfFalse(Rc::new(condition), 0));
                self.statement(body)?;
                self.emit(Instr::Jump(test));
                let exit = self.here();
                self.patch(to_exit, exit);
                self.emit(Instr::ExitLoop);
                let after = self.here();
                self.instrs[enter] = Instr::EnterLoop(Rc::new(LoopInfo {
                    labels,
                    break_pc: after,
                    continue_pc: Some(test),
                    unlabeled_break: true,
                    iterator: None,
                    for_in_slot: None,
                    cleanup: None,
                }));
            }
            Statement::DoWhile {
                condition, body, ..
            } => {
                let labels = std::mem::take(&mut self.pending_labels);
                let enter = self.emit(Instr::Jump(0));
                let start = self.here();
                self.statement(body)?;
                let continue_pc = self.here();
                let condition = self.explode(condition)?;
                self.emit(Instr::JumpIfTrue(Rc::new(condition), start));
                self.emit(Instr::ExitLoop);
                let after = self.here();
                self.instrs[enter] = Instr::EnterLoop(Rc::new(LoopInfo {
                    labels,
                    break_pc: after,
                    continue_pc: Some(continue_pc),
                    unlabeled_break: true,
                    iterator: None,
                    for_in_slot: None,
                    cleanup: None,
                }));
            }
            Statement::For {
                initializer,
                condition,
                update,
                body,
                ..
            } => {
                let labels = std::mem::take(&mut self.pending_labels);
                let lexical = matches!(
                    initializer.as_deref(),
                    Some(
                        Statement::Variable {
                            kind: VariableKind::Let | VariableKind::Const,
                            ..
                        } | Statement::VariableList {
                            kind: VariableKind::Let | VariableKind::Const,
                            ..
                        }
                    )
                );
                let scope_statements = initializer
                    .as_deref()
                    .map(|initializer| vec![initializer.clone()])
                    .unwrap_or_default();
                self.emit(Instr::PushScope(Rc::new(scope_statements)));
                // The head's `using` resources are disposed when the loop is left.
                let region = initializer
                    .as_deref()
                    .is_some_and(|initializer| declares_using(std::slice::from_ref(initializer)))
                    .then(|| self.open_dispose_region());
                if let Some(initializer) = initializer {
                    self.statement(initializer)?;
                }
                let enter = self.emit(Instr::Jump(0));
                let test = self.here();
                let to_exit = match condition {
                    Some(condition) => {
                        let condition = self.explode(condition)?;
                        Some(self.emit(Instr::JumpIfFalse(Rc::new(condition), 0)))
                    }
                    None => None,
                };
                self.statement(body)?;
                let continue_pc = self.here();
                if lexical {
                    self.emit(Instr::CopyScope);
                }
                if let Some(update) = update {
                    let update = self.explode(update)?;
                    self.emit(Instr::Eval(Rc::new(update)));
                }
                self.emit(Instr::Jump(test));
                let exit = self.here();
                if let Some(to_exit) = to_exit {
                    self.patch(to_exit, exit);
                }
                self.emit(Instr::ExitLoop);
                // `break` lands where the region's disposal begins, so it runs too.
                let after = self.here();
                if let Some(region) = region {
                    self.close_dispose_region(region);
                }
                self.emit(Instr::PopScope);
                self.instrs[enter] = Instr::EnterLoop(Rc::new(LoopInfo {
                    labels,
                    break_pc: after,
                    continue_pc: Some(continue_pc),
                    unlabeled_break: true,
                    iterator: None,
                    for_in_slot: None,
                    cleanup: None,
                }));
            }
            Statement::ForOf {
                kind,
                name,
                head_tdz,
                head_assignment,
                iterable,
                body,
                is_await,
                ..
            } => self.for_each(
                true,
                *kind,
                name,
                head_tdz,
                head_assignment.as_deref(),
                iterable,
                body,
                *is_await,
            )?,
            Statement::ForIn {
                kind,
                name,
                head_tdz,
                head_assignment,
                iterable,
                body,
                ..
            } => self.for_each(
                false,
                *kind,
                name,
                head_tdz,
                head_assignment.as_deref(),
                iterable,
                body,
                false,
            )?,
            Statement::ForInExpr {
                target,
                iterable,
                body,
                offset,
            } => {
                // Evaluate the RHS once, then assign each enumerated key to the
                // original reference. The reference itself (including a computed
                // key that suspends) is evaluated anew for each iteration.
                let temporary = self.fresh_temp();
                let assignment = Expr::Assignment {
                    target: Box::new(target.clone()),
                    value: Box::new(Expr::Identifier(temporary.to_string())),
                    offset: *offset,
                    parenthesized_target: false,
                };
                self.for_each(
                    false,
                    VariableKind::Var,
                    &temporary,
                    &[],
                    Some(&assignment),
                    iterable,
                    body,
                    false,
                )?;
            }
            Statement::With { object, body, .. } => {
                let object = self.explode(object)?;
                self.emit(Instr::PushWith(Rc::new(object)));
                self.statement(body)?;
                self.emit(Instr::PopScope);
            }
            Statement::Labeled { label, body, .. } => {
                self.pending_labels.push(Rc::from(label.as_str()));
                if matches!(
                    body.as_ref(),
                    Statement::While { .. }
                        | Statement::DoWhile { .. }
                        | Statement::For { .. }
                        | Statement::ForIn { .. }
                        | Statement::ForInExpr { .. }
                        | Statement::ForOf { .. }
                        | Statement::Labeled { .. }
                ) {
                    return self.statement(body);
                }
                // A labeled block or statement: `break label` leaves it.
                let labels = std::mem::take(&mut self.pending_labels);
                let enter = self.emit(Instr::Jump(0));
                self.statement(body)?;
                self.emit(Instr::ExitLoop);
                let after = self.here();
                self.instrs[enter] = Instr::EnterLoop(Rc::new(LoopInfo {
                    labels,
                    break_pc: after,
                    continue_pc: None,
                    unlabeled_break: false,
                    iterator: None,
                    for_in_slot: None,
                    cleanup: None,
                }));
            }
            Statement::Switch {
                expression, cases, ..
            } => self.switch(expression, cases)?,
            Statement::Try {
                body,
                catch,
                finally,
                ..
            } => self.try_statement(body, catch.as_ref(), finally.as_deref())?,
            Statement::Class {
                name,
                super_class,
                elements,
                source,
                offset,
            } => {
                let result = self.suspending_class(
                    Some(name),
                    Some(name),
                    super_class.as_deref(),
                    elements,
                    source,
                    *offset,
                )?;
                self.emit(Instr::Exec(Rc::new(Statement::Variable {
                    kind: VariableKind::Let,
                    name: name.clone(),
                    value: Some(result.clone()),
                    offset: *offset,
                })));
                if let Expr::Identifier(temp) = result {
                    self.emit(Instr::DropTemp(Rc::from(temp)));
                }
            }
            Statement::Function { .. }
            | Statement::Break(_)
            | Statement::Continue(_)
            | Statement::ParameterDefault { .. }
            | Statement::ParameterPattern { .. } => {
                unreachable!("these never contain a suspension point of this function")
            }
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the loop AST keeps head and body semantics separate"
    )]
    fn for_each(
        &mut self,
        of: bool,
        kind: VariableKind,
        name: &str,
        head_tdz: &[String],
        head_assignment: Option<&Expr>,
        iterable: &Expr,
        body: &Statement,
        is_await: bool,
    ) -> Result<(), JsError> {
        let labels = std::mem::take(&mut self.pending_labels);
        let iterable = if head_tdz.is_empty() {
            self.explode(iterable)?
        } else {
            // The lexical head's temporal dead zone is a scope that survives
            // suspension during RHS evaluation, then is removed before
            // obtaining the iterator / enumerating properties.
            self.emit(Instr::PushScope(Rc::new(vec![Statement::VariableList {
                kind: VariableKind::Let,
                declarations: head_tdz
                    .iter()
                    .cloned()
                    .map(|name| (BindingTarget::Name(name), None))
                    .collect(),
                offset: 0,
            }])));
            let rhs = self.explode(iterable)?;
            let rhs = self.spill(rhs);
            self.emit(Instr::PopScope);
            rhs
        };
        let iterable = Rc::new(iterable);
        let slot = self.fresh_slot();
        let binding = Rc::new(LoopBinding {
            kind,
            name: name.to_owned(),
            // `%t…` can only be constructed by this compiler, never parsed as
            // an identifier. It is a traced coroutine register, not a var.
            temporary: name.starts_with('%'),
        });
        self.emit(if of {
            Instr::ForOfInit {
                iterable,
                slot,
                binding: binding.clone(),
                is_await,
            }
        } else {
            Instr::ForInInit {
                iterable,
                slot,
                binding: binding.clone(),
            }
        });
        let enter = self.emit(Instr::Jump(0));
        let next = self.here();
        let step = if is_await {
            // Call next(), await the result, then bind or finish.
            self.emit(Instr::ForAwaitCall { slot });
            self.emit(Instr::Suspend {
                kind: SuspendKind::Await,
                argument: Some(Rc::new(Expr::Identifier(next_result_name(slot)))),
                target: Rc::from(awaited_result_name(slot)),
            });
            self.emit(Instr::Jump(0))
        } else {
            self.emit(Instr::Jump(0))
        };
        // A `using` binding is disposed at the end of each iteration, however it ends.
        let region = (of && kind.is_disposable()).then(|| self.open_dispose_region());
        if let Some(assignment) = head_assignment {
            let residual = self.explode(assignment)?;
            if !is_hidden(&residual) {
                self.emit(Instr::Eval(Rc::new(residual)));
            }
        }
        self.statement(body)?;
        if let Some(region) = region {
            self.close_dispose_region(region);
        }
        self.emit(Instr::Jump(next));
        let done = self.here();
        self.emit(Instr::ExitLoop);
        let after = self.here();
        if binding.temporary {
            self.emit(Instr::DropTemp(Rc::from(binding.name.as_str())));
        }
        self.instrs[step] = match (of, is_await) {
            (true, true) => Instr::ForAwaitBind {
                slot,
                binding,
                done_pc: done,
            },
            (true, false) => Instr::ForOfNext {
                slot,
                binding,
                done_pc: done,
            },
            (false, _) => Instr::ForInNext {
                slot,
                binding,
                done_pc: done,
            },
        };
        self.instrs[enter] = Instr::EnterLoop(Rc::new(LoopInfo {
            labels,
            break_pc: after,
            continue_pc: Some(next),
            unlabeled_break: true,
            iterator: of.then_some(IteratorClose {
                slot,
                is_async: is_await,
            }),
            for_in_slot: (!of).then_some(slot),
            cleanup: None,
        }));
        Ok(())
    }

    fn switch(
        &mut self,
        expression: &Expr,
        cases: &[(Vec<Expr>, Vec<Statement>)],
    ) -> Result<(), JsError> {
        let labels = std::mem::take(&mut self.pending_labels);
        let discriminant = self.explode(expression)?;
        let discriminant = self.spill(discriminant);
        let all_statements: Vec<Statement> = cases
            .iter()
            .flat_map(|(_, statements)| statements.iter().cloned())
            .collect();
        self.emit(Instr::PushScope(Rc::new(all_statements)));
        let enter = self.emit(Instr::Jump(0));
        // One jump per `case` test; they all land on that case's body.
        let mut test_jumps: Vec<(usize, usize)> = Vec::new();
        for (index, (tests, _)) in cases.iter().enumerate() {
            for test in tests {
                let test = self.explode(test)?;
                let comparison = Expr::Binary {
                    operator: BinaryOp::StrictEqual,
                    left: Box::new(discriminant.clone()),
                    right: Box::new(test),
                    offset: 0,
                };
                let jump = self.emit(Instr::JumpIfTrue(Rc::new(comparison), 0));
                test_jumps.push((jump, index));
            }
        }
        let no_match = self.emit(Instr::Jump(0));
        let mut case_starts = Vec::new();
        for (_, statements) in cases {
            case_starts.push(self.here());
            for statement in statements {
                self.statement(statement)?;
            }
        }
        let end = self.here();
        for (jump, index) in test_jumps {
            self.patch(jump, case_starts[index]);
        }
        let default = cases
            .iter()
            .position(|(tests, _)| tests.is_empty())
            .map_or(end, |index| case_starts[index]);
        self.patch(no_match, default);
        self.emit(Instr::ExitLoop);
        let after = self.here();
        self.emit(Instr::PopScope);
        self.instrs[enter] = Instr::EnterLoop(Rc::new(LoopInfo {
            labels,
            break_pc: after,
            continue_pc: None,
            unlabeled_break: true,
            iterator: None,
            for_in_slot: None,
            cleanup: None,
        }));
        Ok(())
    }

    fn try_statement(
        &mut self,
        body: &[Statement],
        catch: Option<&crate::parser::CatchClause>,
        finally: Option<&[Statement]>,
    ) -> Result<(), JsError> {
        let slot = self.fresh_slot();
        let enter = self.emit(Instr::Jump(0));
        self.emit(Instr::PushScope(Rc::new(body.to_vec())));
        self.scope_body(body)?;
        self.emit(Instr::PopScope);
        let try_exit = self.emit(Instr::Jump(0));
        let mut catch_pc = None;
        let mut catch_exit = None;
        if let Some(catch) = catch {
            catch_pc = Some(self.here());
            // A parameter environment and a block environment must remain
            // distinct across coroutine suspension as in ordinary catch.
            if let Some(parameter) = &catch.parameter {
                self.emit(Instr::CatchBind {
                    parameter: parameter.clone(),
                    slot,
                });
            }
            self.emit(Instr::PushScope(Rc::new(catch.body.clone())));
            self.scope_body(&catch.body)?;
            self.emit(Instr::PopScope);
            if catch.parameter.is_some() {
                self.emit(Instr::PopScope);
            }
            catch_exit = Some(self.emit(Instr::Jump(0)));
        }
        let mut finally_pc = None;
        if let Some(finally) = finally {
            finally_pc = Some(self.here());
            self.emit(Instr::PushScope(Rc::new(finally.to_vec())));
            self.scope_body(finally)?;
            self.emit(Instr::PopScope);
            self.emit(Instr::FinallyEnd { slot });
        }
        let after = self.here();
        self.instrs[enter] = Instr::TryEnter {
            catch_pc,
            finally_pc,
            slot,
        };
        self.instrs[try_exit] = Instr::TryExit {
            finally_pc,
            after_pc: after,
            slot,
        };
        if let Some(catch_exit) = catch_exit {
            self.instrs[catch_exit] = Instr::CatchExit {
                finally_pc,
                after_pc: after,
                slot,
            };
        }
        Ok(())
    }

    // ----------------------------------------------------------- expressions

    /// Store `expression` in a fresh temporary unless it is already a constant
    /// or a temporary, so a later suspension cannot change what it evaluates to.
    fn spill(&mut self, expression: Expr) -> Expr {
        if matches!(expression, Expr::Literal(_)) || is_hidden(&expression) {
            return expression;
        }
        let name = self.fresh_temp();
        self.emit(Instr::SetTemp(name.clone(), Rc::new(expression)));
        Expr::Identifier(name.to_string())
    }

    /// Suspend until `argument` settles; the residual is the awaited value.
    fn await_expression(&mut self, argument: Expr) -> Expr {
        let target = self.fresh_temp();
        self.emit(Instr::Suspend {
            kind: SuspendKind::Await,
            argument: Some(Rc::new(argument)),
            target: target.clone(),
        });
        Expr::Identifier(target.to_string())
    }

    fn explode_named(&mut self, expression: &Expr, name: &str) -> Result<Expr, JsError> {
        if let Expr::Class {
            name: None,
            super_class,
            elements,
            source,
            offset,
        } = expression
            && expr_has_suspend(expression)
        {
            let name = if name == crate::module::DEFAULT_BINDING {
                "default"
            } else {
                name
            };
            return self.suspending_class(
                None,
                Some(name),
                super_class.as_deref(),
                elements,
                source,
                *offset,
            );
        }
        self.explode(expression)
    }

    #[allow(clippy::too_many_arguments)]
    fn suspending_class(
        &mut self,
        binding: Option<&str>,
        function_name: Option<&str>,
        heritage: Option<&Expr>,
        elements: &[ClassElement],
        source: &SourceSpan,
        _offset: usize,
    ) -> Result<Expr, JsError> {
        let slot = self.fresh_slot();
        let result_index = self.next_temp;
        let result = self.fresh_temp();
        let first_temp = self.next_temp;
        let open = self.emit(Instr::Jump(0));
        let heritage = heritage
            .map(|expression| self.explode(expression).map(Rc::new))
            .transpose()?;
        self.emit(Instr::ClassPrepare {
            slot,
            heritage,
            elements: Rc::new(elements.to_vec()),
        });
        let mut remaining = elements.to_vec();
        for element in &mut remaining {
            if let PropertyKey::Computed(expression) = &element.key {
                let expression = self.explode(expression)?;
                let target = self.fresh_temp();
                self.emit(Instr::ClassKey {
                    target: target.clone(),
                    expression: Rc::new(expression),
                });
                element.key = PropertyKey::Computed(Box::new(Expr::Identifier(target.to_string())));
            }
        }
        let class = Rc::new(ResumableClass {
            binding: binding.map(Rc::from),
            function_name: function_name.map(Rc::from),
            slot,
            elements: Rc::new(remaining),
            source: Rc::new(source.clone()),
        });
        self.emit(Instr::ClassFinish {
            class,
            target: result.clone(),
        });
        self.instrs[open] = Instr::ClassOpen {
            binding: binding.map(Rc::from),
            info: Rc::new(LoopInfo {
                labels: Vec::new(),
                break_pc: self.here(),
                continue_pc: None,
                unlabeled_break: false,
                iterator: None,
                for_in_slot: None,
                cleanup: Some(CleanupRegion {
                    slot,
                    temps: HiddenTemps {
                        first: first_temp,
                        end: self.next_temp,
                        result: Some(result_index),
                    },
                }),
            }),
        };
        Ok(Expr::Identifier(result.to_string()))
    }

    /// Rewrite `expression` into instructions plus a suspension-free residual
    /// expression, preserving left-to-right evaluation.
    fn explode(&mut self, expression: &Expr) -> Result<Expr, JsError> {
        if !expr_has_suspend(expression) {
            return Ok(expression.clone());
        }
        match expression {
            Expr::Await(operand) => {
                let argument = self.explode(operand)?;
                Ok(self.await_expression(argument))
            }
            Expr::Yield {
                argument, delegate, ..
            } => {
                let argument = match argument {
                    Some(argument) => self.explode(argument)?,
                    None => Expr::Literal(JsValue::Undefined),
                };
                let (kind, argument) = if *delegate && self.async_generator {
                    // `yield*` does not await its operand: the inner iterator's
                    // results are awaited instead.
                    (SuspendKind::AsyncYieldDelegate, argument)
                } else if *delegate {
                    (SuspendKind::YieldDelegate, argument)
                } else if self.async_generator {
                    // `yield v` in an async generator awaits `v` first.
                    (SuspendKind::AsyncYield, self.await_expression(argument))
                } else {
                    (SuspendKind::Yield, argument)
                };
                let target = self.fresh_temp();
                self.emit(Instr::Suspend {
                    kind,
                    argument: Some(Rc::new(argument)),
                    target: target.clone(),
                });
                Ok(Expr::Identifier(target.to_string()))
            }
            Expr::Binary {
                operator,
                left,
                right,
                offset,
            } => {
                let logical = matches!(
                    operator,
                    BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::Nullish
                );
                if logical && expr_has_suspend(right) {
                    // `a && await b`: the right side only runs when the left
                    // does not decide the result.
                    let left = self.explode(left)?;
                    let result = self.fresh_temp();
                    self.emit(Instr::SetTemp(result.clone(), Rc::new(left)));
                    let identifier = Expr::Identifier(result.to_string());
                    let skip = match operator {
                        BinaryOp::LogicalAnd => {
                            self.emit(Instr::JumpIfFalse(Rc::new(identifier.clone()), 0))
                        }
                        BinaryOp::LogicalOr => {
                            self.emit(Instr::JumpIfTrue(Rc::new(identifier.clone()), 0))
                        }
                        _ => {
                            // `a ?? b` keeps `a` unless it is null or undefined.
                            // Annex B HTMLDDA is loosely equal to null, but
                            // nullish coalescing short-circuits on the actual
                            // Undefined and Null types only.
                            let different = |value| Expr::Binary {
                                operator: BinaryOp::StrictNotEqual,
                                left: Box::new(identifier.clone()),
                                right: Box::new(Expr::Literal(value)),
                                offset: *offset,
                            };
                            let not_nullish = Expr::Binary {
                                operator: BinaryOp::LogicalAnd,
                                left: Box::new(different(JsValue::Null)),
                                right: Box::new(different(JsValue::Undefined)),
                                offset: *offset,
                            };
                            self.emit(Instr::JumpIfTrue(Rc::new(not_nullish), 0))
                        }
                    };
                    let right = self.explode(right)?;
                    self.emit(Instr::SetTemp(result, Rc::new(right)));
                    let end = self.here();
                    self.patch(skip, end);
                    return Ok(identifier);
                }
                let mut left = self.explode(left)?;
                if expr_has_suspend(right) {
                    left = self.spill(left);
                }
                let right = self.explode(right)?;
                Ok(Expr::Binary {
                    operator: *operator,
                    left: Box::new(left),
                    right: Box::new(right),
                    offset: *offset,
                })
            }
            Expr::Conditional {
                condition,
                consequent,
                alternate,
                offset,
            } => {
                let condition = self.explode(condition)?;
                if !expr_has_suspend(consequent) && !expr_has_suspend(alternate) {
                    return Ok(Expr::Conditional {
                        condition: Box::new(condition),
                        consequent: consequent.clone(),
                        alternate: alternate.clone(),
                        offset: *offset,
                    });
                }
                let result = self.fresh_temp();
                let to_else = self.emit(Instr::JumpIfFalse(Rc::new(condition), 0));
                let consequent = self.explode(consequent)?;
                self.emit(Instr::SetTemp(result.clone(), Rc::new(consequent)));
                let to_end = self.emit(Instr::Jump(0));
                let else_pc = self.here();
                self.patch(to_else, else_pc);
                let alternate = self.explode(alternate)?;
                self.emit(Instr::SetTemp(result.clone(), Rc::new(alternate)));
                let end = self.here();
                self.patch(to_end, end);
                Ok(Expr::Identifier(result.to_string()))
            }
            Expr::Unary {
                operator: UnaryOp::Delete,
                operand,
                offset,
            } if matches!(operand.as_ref(), Expr::OptionalChain(_)) => {
                let Expr::OptionalChain(inner) = operand.as_ref() else {
                    unreachable!()
                };
                self.explode_optional_chain(inner, Some(*offset))
            }
            Expr::Unary {
                operator,
                operand,
                offset,
            } => Ok(Expr::Unary {
                operator: *operator,
                operand: Box::new(self.explode(operand)?),
                offset: *offset,
            }),
            Expr::Spread(inner) => Ok(Expr::Spread(Box::new(self.explode(inner)?))),
            Expr::Member {
                object,
                property,
                offset,
            } => Ok(Expr::Member {
                object: Box::new(self.explode(object)?),
                property: property.clone(),
                offset: *offset,
            }),
            Expr::ComputedMember {
                object,
                property,
                offset,
            } => {
                let mut object = self.explode(object)?;
                if expr_has_suspend(property) {
                    object = self.spill(object);
                }
                Ok(Expr::ComputedMember {
                    object: Box::new(object),
                    property: Box::new(self.explode(property)?),
                    offset: *offset,
                })
            }
            Expr::Call {
                callee,
                arguments,
                strict,
                ..
            } => self.explode_prepared_call(callee, arguments, *strict, &mut Vec::new()),
            Expr::New {
                constructor,
                arguments,
                offset,
            } => {
                let mut constructor = self.explode(constructor)?;
                if arguments.iter().any(expr_has_suspend) {
                    constructor = self.spill(constructor);
                }
                let arguments = self.explode_list(arguments)?;
                Ok(Expr::New {
                    constructor: Box::new(constructor),
                    arguments,
                    offset: *offset,
                })
            }
            Expr::Array {
                elements,
                trailing_comma,
            } => Ok(Expr::Array {
                elements: self.explode_list(elements)?,
                trailing_comma: *trailing_comma,
            }),
            Expr::Sequence(expressions) => {
                let mut residual = Expr::Literal(JsValue::Undefined);
                let last = expressions.len().saturating_sub(1);
                for (index, expression) in expressions.iter().enumerate() {
                    let value = self.explode(expression)?;
                    if index == last {
                        residual = value;
                    } else if !is_hidden(&value) {
                        self.emit(Instr::Eval(Rc::new(value)));
                    }
                }
                Ok(residual)
            }
            Expr::Object {
                properties,
                trailing_comma,
            } => {
                let mut exploded = Vec::with_capacity(properties.len());
                // A property suspends through its computed key or its value. Every
                // key and value before the last suspending one is computed first, in
                // source order, into a hidden temporary.
                let suspends = |property: &ObjectProperty| {
                    expr_has_suspend(&property.value)
                        || matches!(&property.key, PropertyKey::Computed(key) if expr_has_suspend(key))
                };
                let last_suspending = properties.iter().rposition(suspends).unwrap_or(0);
                for (index, property) in properties.iter().enumerate() {
                    let key = match &property.key {
                        PropertyKey::Computed(key) => {
                            let mut key = self.explode(key)?;
                            // The key runs before anything the property or a later
                            // one suspends on, so it is computed now unless nothing
                            // after it suspends.
                            if index < last_suspending
                                || (index == last_suspending && expr_has_suspend(&property.value))
                            {
                                key = self.spill(key);
                            }
                            PropertyKey::Computed(Box::new(key))
                        }
                        other => other.clone(),
                    };
                    let mut value = if let PropertyKey::Static(name) = &property.key {
                        self.explode_named(&property.value, name.as_str())?
                    } else {
                        self.explode(&property.value)?
                    };
                    if index < last_suspending && property.accessor.is_none() && !property.method {
                        value = self.spill(value);
                    }
                    exploded.push(ObjectProperty {
                        key,
                        value,
                        accessor: property.accessor,
                        shorthand: false,
                        method: property.method,
                    });
                }
                Ok(Expr::Object {
                    properties: exploded,
                    trailing_comma: *trailing_comma,
                })
            }
            Expr::Assignment {
                target,
                value,
                offset,
                parenthesized_target,
            } => {
                // Destructuring assignment first evaluates the RHS, then the
                // targets in their actual iterator order. Hoisting a yield in
                // a target before opening its iterator would be observably wrong.
                if matches!(target.as_ref(), Expr::Array { .. } | Expr::Object { .. })
                    && expr_has_suspend(target)
                {
                    let rhs = self.explode(value)?;
                    let rhs = self.spill(rhs);
                    self.assignment_pattern(target, rhs.clone())?;
                    return Ok(rhs);
                }
                let target = self.explode_target(target, expr_has_suspend(value))?;
                let value = if let Expr::Identifier(name) = &target {
                    self.explode_named(value, name)?
                } else {
                    self.explode(value)?
                };
                Ok(Expr::Assignment {
                    target: Box::new(target),
                    value: Box::new(value),
                    offset: *offset,
                    parenthesized_target: *parenthesized_target,
                })
            }
            Expr::CompoundAssignment {
                target,
                operator,
                value,
                offset,
            } => {
                // `x += await y` reads `x` before the await.
                let target = self.explode_target(target, true)?;
                let old = self.spill(target.clone());
                let value = self.explode(value)?;
                Ok(Expr::Assignment {
                    target: Box::new(target),
                    value: Box::new(Expr::Binary {
                        operator: *operator,
                        left: Box::new(old),
                        right: Box::new(value),
                        offset: *offset,
                    }),
                    offset: *offset,
                    parenthesized_target: false,
                })
            }
            Expr::TaggedTemplate {
                tag,
                site,
                quasis,
                expressions,
                offset,
            } => {
                let tag = self.explode_callee(tag, true)?;
                let expressions = self.explode_list(expressions)?;
                Ok(Expr::TaggedTemplate {
                    tag: Box::new(tag),
                    site: site.clone(),
                    quasis: quasis.clone(),
                    expressions,
                    offset: *offset,
                })
            }
            Expr::Update { offset, .. } => Err(unsupported("an update expression", *offset)),
            Expr::LogicalAssignment { offset, .. } => {
                Err(unsupported("a logical assignment", *offset))
            }
            Expr::OptionalChain(inner) => self.explode_optional_chain(inner, None),
            Expr::OptionalGuard(_) => Err(unsupported("an unbounded optional guard", 0)),
            Expr::SuperCall { offset, .. } | Expr::SuperMember { offset, .. } => {
                Err(unsupported("a `super` expression", *offset))
            }
            Expr::SuperComputedMember { offset, .. } => {
                Err(unsupported("a `super` expression", *offset))
            }
            Expr::PrivateMember {
                object,
                name,
                offset,
            } => Ok(Expr::PrivateMember {
                object: Box::new(self.explode(object)?),
                name: name.clone(),
                offset: *offset,
            }),
            Expr::PrivateIn {
                name,
                object,
                offset,
            } => Ok(Expr::PrivateIn {
                object: Box::new(self.explode(object)?),
                name: name.clone(),
                offset: *offset,
            }),
            Expr::Class {
                name,
                super_class,
                elements,
                source,
                offset,
            } => self.suspending_class(
                name.as_deref(),
                name.as_deref(),
                super_class.as_deref(),
                elements,
                source,
                *offset,
            ),
            Expr::Literal(_)
            | Expr::Elision
            | Expr::RegexLiteral { .. }
            | Expr::This
            | Expr::Identifier(_)
            | Expr::Function { .. }
            | Expr::Arrow { .. }
            | Expr::NewTarget => unreachable!("these contain no suspension point"),
        }
    }

    /// Lower one complete optional-chain region. Every guard on its spine
    /// branches to the same short-circuit result, before property keys or
    /// call arguments are evaluated. Nested parentheses form another region.
    fn explode_optional_chain(
        &mut self,
        inner: &Expr,
        delete_offset: Option<usize>,
    ) -> Result<Expr, JsError> {
        let target = self.fresh_temp();
        let first_temp = self.next_temp;
        let mut guards = Vec::new();
        let expression = self.explode_chain_expression(inner, &mut guards)?;
        let expression = if let Some(offset) = delete_offset {
            // A call result is a value, never a Reference. A successful
            // property access must instead run the ordinary delete operation.
            if matches!(
                expression,
                Expr::Member { .. } | Expr::ComputedMember { .. }
            ) {
                Expr::Unary {
                    operator: UnaryOp::Delete,
                    operand: Box::new(expression),
                    offset,
                }
            } else {
                if !is_hidden(&expression) {
                    self.emit(Instr::Eval(Rc::new(expression)));
                }
                Expr::Literal(JsValue::Boolean(true))
            }
        } else {
            expression
        };
        self.emit(Instr::SetTemp(target.clone(), Rc::new(expression)));
        self.finish_chain_guards(
            guards,
            &[(
                target.clone(),
                if delete_offset.is_some() {
                    JsValue::Boolean(true)
                } else {
                    JsValue::Undefined
                },
            )],
        );
        // The short-circuit branch can skip instructions that normally
        // discard its call intermediates. Either branch clears the whole
        // temporary region once its result is retained.
        self.drop_temp_range(first_temp, &[]);
        Ok(Expr::Identifier(target.to_string()))
    }

    fn drop_temp_range(&mut self, first: usize, except: &[&str]) {
        for index in first..self.next_temp {
            let name = temp_name(index);
            if !except.contains(&name.as_str()) {
                self.emit(Instr::DropTemp(Rc::from(name)));
            }
        }
    }

    fn finish_chain_guards(&mut self, guards: Vec<usize>, short_values: &[(Rc<str>, JsValue)]) {
        if guards.is_empty() {
            return;
        }
        let end_jump = self.emit(Instr::Jump(0));
        let short_pc = self.here();
        for guard in guards {
            self.patch(guard, short_pc);
        }
        for (name, value) in short_values {
            self.emit(Instr::SetTemp(
                name.clone(),
                Rc::new(Expr::Literal(value.clone())),
            ));
        }
        self.patch(end_jump, self.here());
    }

    fn explode_chain_expression(
        &mut self,
        expression: &Expr,
        guards: &mut Vec<usize>,
    ) -> Result<Expr, JsError> {
        match expression {
            Expr::OptionalGuard(inner) => {
                let base = self.explode_chain_expression(inner, guards)?;
                let base = self.spill(base);
                guards.push(self.emit(Instr::JumpIfNullish(Rc::new(base.clone()), 0)));
                Ok(base)
            }
            Expr::Member {
                object,
                property,
                offset,
            } => Ok(Expr::Member {
                object: Box::new(self.explode_chain_expression(object, guards)?),
                property: property.clone(),
                offset: *offset,
            }),
            Expr::ComputedMember {
                object,
                property,
                offset,
            } => {
                let mut object = self.explode_chain_expression(object, guards)?;
                if expr_has_suspend(property) {
                    object = self.spill(object);
                }
                Ok(Expr::ComputedMember {
                    object: Box::new(object),
                    property: Box::new(self.explode(property)?),
                    offset: *offset,
                })
            }
            Expr::PrivateMember {
                object,
                name,
                offset,
            } => Ok(Expr::PrivateMember {
                object: Box::new(self.explode_chain_expression(object, guards)?),
                name: name.clone(),
                offset: *offset,
            }),
            Expr::Call {
                callee,
                arguments,
                strict,
                ..
            } => self.explode_prepared_call(callee, arguments, *strict, guards),
            // An OptionalChain node here is a parenthesized inner chain,
            // not an extension of the caller's short-circuit region.
            _ => self.explode(expression),
        }
    }

    fn prepare_chain_callee(
        &mut self,
        callee: &Expr,
        guards: &mut Vec<usize>,
    ) -> Result<(Rc<str>, Rc<str>), JsError> {
        match callee {
            Expr::OptionalGuard(inner) => {
                let (value, receiver) = self.prepare_chain_callee(inner, guards)?;
                guards.push(self.emit(Instr::JumpIfNullish(
                    Rc::new(Expr::Identifier(value.to_string())),
                    0,
                )));
                Ok((value, receiver))
            }
            Expr::OptionalChain(inner) => {
                // (obj?.m)() retains the successful reference's receiver;
                // if the inner chain short-circuits, only the inner chain
                // ends and the surrounding call can still evaluate its args.
                let first_temp = self.next_temp;
                let mut inner_guards = Vec::new();
                let (value, receiver) = self.prepare_chain_callee(inner, &mut inner_guards)?;
                self.finish_chain_guards(
                    inner_guards,
                    &[
                        (value.clone(), JsValue::Undefined),
                        (receiver.clone(), JsValue::Undefined),
                    ],
                );
                self.drop_temp_range(first_temp, &[&value, &receiver]);
                Ok((value, receiver))
            }
            _ => {
                let first_temp = self.next_temp;
                let callee = self.explode_chain_expression(callee, guards)?;
                let value = self.fresh_temp();
                let receiver = self.fresh_temp();
                self.emit(Instr::PrepareCallReference {
                    expression: Rc::new(callee),
                    value: value.clone(),
                    receiver: receiver.clone(),
                });
                self.drop_temp_range(first_temp, &[&value, &receiver]);
                Ok((value, receiver))
            }
        }
    }

    /// A call's reference and every argument including an earlier spread
    /// must be evaluated before any later suspension. Capturing the actual
    /// values avoids invoking getters twice or replaying a spread iterator.
    fn explode_prepared_call(
        &mut self,
        callee: &Expr,
        arguments: &[Expr],
        strict: bool,
        guards: &mut Vec<usize>,
    ) -> Result<Expr, JsError> {
        let direct_eval = matches!(callee, Expr::Identifier(name) if name == "eval");
        let (value, receiver) = self.prepare_chain_callee(callee, guards)?;
        let list = self.fresh_temp();
        self.emit(Instr::BeginCallArguments(list.clone()));
        for argument in arguments {
            let first_temp = self.next_temp;
            let expression = self.explode(argument)?;
            self.emit(Instr::CaptureCallArgument {
                list: list.clone(),
                expression: Rc::new(expression),
            });
            self.drop_temp_range(first_temp, &[]);
        }
        let target = self.fresh_temp();
        self.emit(Instr::InvokePreparedCall {
            value: value.clone(),
            receiver: receiver.clone(),
            arguments: list.clone(),
            target: target.clone(),
            direct_eval,
            strict,
        });
        for name in [list, value, receiver] {
            self.emit(Instr::DropTemp(name));
        }
        Ok(Expr::Identifier(target.to_string()))
    }

    /// Explode a call's callee, keeping a method call's receiver intact.
    fn explode_callee(&mut self, callee: &Expr, later_suspends: bool) -> Result<Expr, JsError> {
        match callee {
            Expr::Member {
                object,
                property,
                offset,
            } => {
                let mut object = self.explode(object)?;
                if later_suspends {
                    object = self.spill(object);
                }
                Ok(Expr::Member {
                    object: Box::new(object),
                    property: property.clone(),
                    offset: *offset,
                })
            }
            Expr::ComputedMember {
                object,
                property,
                offset,
            } => {
                let mut object = self.explode(object)?;
                if later_suspends || expr_has_suspend(property) {
                    object = self.spill(object);
                }
                let property = self.explode(property)?;
                let property = if later_suspends {
                    self.spill(property)
                } else {
                    property
                };
                Ok(Expr::ComputedMember {
                    object: Box::new(object),
                    property: Box::new(property),
                    offset: *offset,
                })
            }
            Expr::PrivateMember {
                object,
                name,
                offset,
            } => {
                let mut object = self.explode(object)?;
                if later_suspends {
                    object = self.spill(object);
                }
                Ok(Expr::PrivateMember {
                    object: Box::new(object),
                    name: name.clone(),
                    offset: *offset,
                })
            }
            other => self.explode(other),
        }
    }

    /// Explode the target of an assignment so its object and key are fixed
    /// before the right-hand side runs.
    fn explode_target(&mut self, target: &Expr, value_suspends: bool) -> Result<Expr, JsError> {
        match target {
            Expr::Member {
                object,
                property,
                offset,
            } => {
                let mut object = self.explode(object)?;
                if value_suspends {
                    object = self.spill(object);
                }
                Ok(Expr::Member {
                    object: Box::new(object),
                    property: property.clone(),
                    offset: *offset,
                })
            }
            Expr::ComputedMember {
                object,
                property,
                offset,
            } => {
                let mut object = self.explode(object)?;
                if expr_has_suspend(property) {
                    object = self.spill(object);
                }
                let mut property = self.explode(property)?;
                if value_suspends {
                    object = self.spill(object);
                    property = self.spill(property);
                }
                Ok(Expr::ComputedMember {
                    object: Box::new(object),
                    property: Box::new(property),
                    offset: *offset,
                })
            }
            Expr::PrivateMember {
                object,
                name,
                offset,
            } => {
                let mut object = self.explode(object)?;
                if value_suspends {
                    object = self.spill(object);
                }
                Ok(Expr::PrivateMember {
                    object: Box::new(object),
                    name: name.clone(),
                    offset: *offset,
                })
            }
            other => Ok(other.clone()),
        }
    }

    /// Emit a resumable array assignment. The iterator is not materialized:
    /// each element consumes one step after its target reference is captured,
    /// and the unwind stack owns the live record across yield/await.
    fn array_assignment_pattern(&mut self, pattern: &Expr, source: Expr) -> Result<(), JsError> {
        let Expr::Array { elements, .. } = pattern else {
            unreachable!("array pattern compiler received another target");
        };
        let slot = self.fresh_slot();
        let first_temp = self.next_temp;
        // The RHS value is also the expression's normal result, so its
        // temporary survives PatternFinish but not an abrupt exit.
        let result_temp = match &source {
            Expr::Identifier(name) => name.strip_prefix("%t").and_then(|index| index.parse().ok()),
            _ => None,
        };
        let open = self.emit(Instr::Jump(0));
        for element in elements {
            match element {
                Expr::Elision => {
                    self.emit(Instr::PatternStep { slot, target: None });
                }
                Expr::Spread(target) => self.pattern_element(slot, target, true)?,
                target => self.pattern_element(slot, target, false)?,
            }
        }
        self.emit(Instr::PatternFinish { slot });
        self.instrs[open] = Instr::PatternOpen {
            source: Rc::new(source),
            info: Rc::new(LoopInfo {
                labels: Vec::new(),
                break_pc: 0,
                continue_pc: None,
                unlabeled_break: false,
                iterator: Some(IteratorClose {
                    slot,
                    is_async: false,
                }),
                for_in_slot: None,
                cleanup: Some(CleanupRegion {
                    slot,
                    temps: HiddenTemps {
                        first: first_temp,
                        end: self.next_temp,
                        result: result_temp,
                    },
                }),
            }),
        };
        Ok(())
    }

    /// Lower only a binding subtree that suspends. For an ordinary subtree,
    /// use the existing declaration `BindingInitialization` implementation.
    /// Iterator and object-pattern regions keep partially initialized
    /// declarations, excluded keys and the source alive across suspension.
    fn binding_pattern(
        &mut self,
        pattern: &BindingPattern,
        source: Expr,
        kind: VariableKind,
        offset: usize,
    ) -> Result<(), JsError> {
        if !pattern_has_suspend(pattern) {
            self.emit(Instr::Exec(Rc::new(Statement::VariableList {
                kind,
                declarations: vec![(BindingTarget::Pattern(pattern.clone()), Some(source))],
                offset,
            })));
            return Ok(());
        }
        match pattern {
            BindingPattern::Identifier(_) => unreachable!("a binding identifier cannot suspend"),
            BindingPattern::Default {
                pattern,
                value: fallback,
            } => {
                let value = self.fresh_temp();
                self.emit(Instr::SetTemp(value.clone(), Rc::new(source)));
                let condition = Expr::Binary {
                    operator: BinaryOp::StrictEqual,
                    left: Box::new(Expr::Identifier(value.to_string())),
                    right: Box::new(Expr::Literal(JsValue::Undefined)),
                    offset,
                };
                let skip = self.emit(Instr::JumpIfFalse(Rc::new(condition), 0));
                let fallback = if let BindingPattern::Identifier(name) = pattern.as_ref() {
                    self.explode_named(fallback, name)?
                } else {
                    self.explode(fallback)?
                };
                if let BindingPattern::Identifier(name) = pattern.as_ref() {
                    self.emit(Instr::SetTempNamed {
                        target: value.clone(),
                        expression: Rc::new(fallback),
                        name: Rc::from(name.as_str()),
                    });
                } else {
                    self.emit(Instr::SetTemp(value.clone(), Rc::new(fallback)));
                }
                self.patch(skip, self.here());
                self.binding_pattern(pattern, Expr::Identifier(value.to_string()), kind, offset)?;
                self.emit(Instr::DropTemp(value));
                Ok(())
            }
            BindingPattern::Array { elements, rest } => {
                self.array_binding_pattern(elements, rest.as_deref(), source, kind, offset)
            }
            BindingPattern::Object { properties, rest } => {
                self.object_binding_pattern(properties, rest.as_deref(), source, kind, offset)
            }
        }
    }

    fn array_binding_pattern(
        &mut self,
        elements: &[Option<BindingPattern>],
        rest: Option<&BindingPattern>,
        source: Expr,
        kind: VariableKind,
        offset: usize,
    ) -> Result<(), JsError> {
        let slot = self.fresh_slot();
        let first_temp = self.next_temp;
        let result_temp = match &source {
            Expr::Identifier(name) => name.strip_prefix("%t").and_then(|index| index.parse().ok()),
            _ => None,
        };
        let open = self.emit(Instr::Jump(0));
        for element in elements {
            if let Some(pattern) = element {
                let value = self.fresh_temp();
                self.emit(Instr::PatternStep {
                    slot,
                    target: Some(value.clone()),
                });
                self.binding_pattern(pattern, Expr::Identifier(value.to_string()), kind, offset)?;
            } else {
                self.emit(Instr::PatternStep { slot, target: None });
            }
        }
        if let Some(rest) = rest {
            let value = self.fresh_temp();
            self.emit(Instr::PatternRest {
                slot,
                target: value.clone(),
            });
            self.binding_pattern(rest, Expr::Identifier(value.to_string()), kind, offset)?;
        }
        self.emit(Instr::PatternFinish { slot });
        self.instrs[open] = Instr::PatternOpen {
            source: Rc::new(source),
            info: Rc::new(LoopInfo {
                labels: Vec::new(),
                break_pc: 0,
                continue_pc: None,
                unlabeled_break: false,
                iterator: Some(IteratorClose {
                    slot,
                    is_async: false,
                }),
                for_in_slot: None,
                cleanup: Some(CleanupRegion {
                    slot,
                    temps: HiddenTemps {
                        first: first_temp,
                        end: self.next_temp,
                        result: result_temp,
                    },
                }),
            }),
        };
        Ok(())
    }

    fn object_binding_pattern(
        &mut self,
        properties: &[(PropertyKey, BindingPattern)],
        rest: Option<&BindingPattern>,
        source: Expr,
        kind: VariableKind,
        offset: usize,
    ) -> Result<(), JsError> {
        let slot = self.fresh_slot();
        let first_temp = self.next_temp;
        let result_temp = match &source {
            Expr::Identifier(name) => name.strip_prefix("%t").and_then(|index| index.parse().ok()),
            _ => None,
        };
        let open = self.emit(Instr::Jump(0));
        for (key, pattern) in properties {
            let key = match key {
                PropertyKey::Computed(key) => PropertyKey::Computed(Box::new(self.explode(key)?)),
                key => key.clone(),
            };
            self.emit(Instr::ObjectPatternKey { slot, key });
            let value = self.fresh_temp();
            self.emit(Instr::ObjectPatternGet {
                slot,
                target: value.clone(),
            });
            self.binding_pattern(pattern, Expr::Identifier(value.to_string()), kind, offset)?;
        }
        if let Some(rest) = rest {
            let value = self.fresh_temp();
            self.emit(Instr::ObjectPatternRest {
                slot,
                target: value.clone(),
            });
            self.binding_pattern(rest, Expr::Identifier(value.to_string()), kind, offset)?;
        }
        self.emit(Instr::PatternFinish { slot });
        self.instrs[open] = Instr::ObjectPatternOpen {
            source: Rc::new(source),
            info: Rc::new(LoopInfo {
                labels: Vec::new(),
                break_pc: 0,
                continue_pc: None,
                unlabeled_break: false,
                iterator: None,
                for_in_slot: None,
                cleanup: Some(CleanupRegion {
                    slot,
                    temps: HiddenTemps {
                        first: first_temp,
                        end: self.next_temp,
                        result: result_temp,
                    },
                }),
            }),
        };
        Ok(())
    }

    fn assignment_pattern(&mut self, pattern: &Expr, source: Expr) -> Result<(), JsError> {
        match pattern {
            Expr::Array { .. } => self.array_assignment_pattern(pattern, source),
            Expr::Object { .. } => self.object_assignment_pattern(pattern, source),
            _ => unreachable!("only array and object patterns can suspend"),
        }
    }

    fn object_assignment_pattern(&mut self, pattern: &Expr, source: Expr) -> Result<(), JsError> {
        let Expr::Object { properties, .. } = pattern else {
            unreachable!("object pattern compiler received another target");
        };
        let slot = self.fresh_slot();
        let first_temp = self.next_temp;
        let result_temp = match &source {
            Expr::Identifier(name) => name.strip_prefix("%t").and_then(|index| index.parse().ok()),
            _ => None,
        };
        let open = self.emit(Instr::Jump(0));
        for property in properties {
            let rest = matches!(&property.key, PropertyKey::Spread);
            if !rest {
                let key = match &property.key {
                    PropertyKey::Computed(key) => {
                        PropertyKey::Computed(Box::new(self.explode(key)?))
                    }
                    key => key.clone(),
                };
                self.emit(Instr::ObjectPatternKey { slot, key });
            }
            let (target, default) = match &property.value {
                Expr::Assignment { target, value, .. } => (target.as_ref(), Some(value.as_ref())),
                target => (target, None),
            };
            let reference = self.capture_pattern_target(target)?;
            let value = self.fresh_temp();
            self.emit(if rest {
                Instr::ObjectPatternRest {
                    slot,
                    target: value.clone(),
                }
            } else {
                Instr::ObjectPatternGet {
                    slot,
                    target: value.clone(),
                }
            });
            self.assign_pattern_value(target, default, reference, &value)?;
        }
        self.emit(Instr::PatternFinish { slot });
        self.instrs[open] = Instr::ObjectPatternOpen {
            source: Rc::new(source),
            info: Rc::new(LoopInfo {
                labels: Vec::new(),
                break_pc: 0,
                continue_pc: None,
                unlabeled_break: false,
                iterator: None,
                for_in_slot: None,
                cleanup: Some(CleanupRegion {
                    slot,
                    temps: HiddenTemps {
                        first: first_temp,
                        end: self.next_temp,
                        result: result_temp,
                    },
                }),
            }),
        };
        Ok(())
    }

    fn pattern_element(
        &mut self,
        iterator: usize,
        element: &Expr,
        rest: bool,
    ) -> Result<(), JsError> {
        let (target, default) = match element {
            Expr::Assignment { target, value, .. } => (target.as_ref(), Some(value.as_ref())),
            target => (target, None),
        };
        let reference = self.capture_pattern_target(target)?;
        let value = self.fresh_temp();
        if rest {
            self.emit(Instr::PatternRest {
                slot: iterator,
                target: value.clone(),
            });
        } else {
            self.emit(Instr::PatternStep {
                slot: iterator,
                target: Some(value.clone()),
            });
        }
        self.assign_pattern_value(target, default, reference, &value)
    }

    fn capture_pattern_target(&mut self, target: &Expr) -> Result<Option<usize>, JsError> {
        let reference = if matches!(target, Expr::Array { .. } | Expr::Object { .. }) {
            None
        } else {
            let target = match target {
                Expr::ComputedMember {
                    object,
                    property,
                    offset,
                } => {
                    // Even a non-suspending key can allocate/collect; pin the
                    // evaluated base in a hidden value before evaluating it.
                    let base = self.explode(object)?;
                    let base = self.spill(base);
                    let key = self.explode(property)?;
                    Expr::ComputedMember {
                        object: Box::new(base),
                        property: Box::new(key),
                        offset: *offset,
                    }
                }
                Expr::PrivateMember {
                    object,
                    name,
                    offset,
                } => Expr::PrivateMember {
                    object: Box::new(self.explode(object)?),
                    name: name.clone(),
                    offset: *offset,
                },
                Expr::SuperComputedMember { property, offset } if expr_has_suspend(property) => {
                    return Err(unsupported(
                        "a suspending super reference in a pattern",
                        *offset,
                    ));
                }
                target => self.explode_target(target, false)?,
            };
            let slot = self.fresh_slot();
            self.emit(Instr::CapturePatternReference {
                slot,
                target: Rc::new(target),
            });
            Some(slot)
        };
        Ok(reference)
    }

    fn assign_pattern_value(
        &mut self,
        target: &Expr,
        default: Option<&Expr>,
        reference: Option<usize>,
        value: &Rc<str>,
    ) -> Result<(), JsError> {
        if let Some(default) = default {
            let condition = Expr::Binary {
                operator: BinaryOp::StrictEqual,
                left: Box::new(Expr::Identifier(value.to_string())),
                right: Box::new(Expr::Literal(JsValue::Undefined)),
                offset: 0,
            };
            let skip = self.emit(Instr::JumpIfFalse(Rc::new(condition), 0));
            let default = self.explode(default)?;
            if let Expr::Identifier(name) = target {
                self.emit(Instr::SetTempNamed {
                    target: value.clone(),
                    expression: Rc::new(default),
                    name: Rc::from(name.as_str()),
                });
            } else {
                self.emit(Instr::SetTemp(value.clone(), Rc::new(default)));
            }
            self.patch(skip, self.here());
        }
        let value = Expr::Identifier(value.to_string());
        if let Some(slot) = reference {
            self.emit(Instr::AssignPatternReference {
                slot,
                value: Rc::new(value),
            });
        } else if expr_has_suspend(target) {
            self.assignment_pattern(target, value)?;
        } else {
            // A nested pattern without suspension uses the same ordinary
            // destructuring algorithms as a non-coroutine assignment.
            self.emit(Instr::Eval(Rc::new(Expr::Assignment {
                target: Box::new(target.clone()),
                value: Box::new(value),
                offset: 0,
                parenthesized_target: false,
            })));
        }
        Ok(())
    }

    /// Explode an argument or element list, spilling each earlier item when a
    /// later one suspends.
    fn explode_list(&mut self, items: &[Expr]) -> Result<Vec<Expr>, JsError> {
        let last_suspending = items.iter().rposition(expr_has_suspend);
        let mut exploded = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let mut value = self.explode(item)?;
            if last_suspending.is_some_and(|last| index < last) {
                value = match value {
                    Expr::Spread(inner) => Expr::Spread(Box::new(self.spill(*inner))),
                    other => self.spill(other),
                };
            }
            exploded.push(value);
        }
        Ok(exploded)
    }
}
