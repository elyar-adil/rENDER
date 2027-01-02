#![allow(
    clippy::cast_precision_loss,
    clippy::match_same_arms,
    clippy::too_many_lines,
    clippy::uninlined_format_args,
    clippy::unused_self
)]

use super::lexer::{SourceText, TemplatePart, Token, TokenKind, Tokens, source_units};
use super::{JsError, JsErrorKind, RuntimeLimits};
use crate::JsValue;
use crate::annex_b;
use crate::module::{
    DEFAULT_BINDING, IMPORT_META_BINDING, ImportEntry, ImportName, ImportPhase, IndirectExport,
    ModuleInfo, ModuleRequest,
};
use crate::utf16::JsString;
use crate::value::PropertyNameKey;
use crate::value::number_to_string;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Words that are reserved in every context but are not keyword tokens. The
/// lexer hands them out as identifiers, so the parser refuses them where a name
/// is bound or referenced. An escaped spelling decodes to the same name, which
/// the spec also refuses (ECMA-262 12.7.2).
const ALWAYS_RESERVED_NAMES: &[&str] = &[
    "class", "debugger", "enum", "export", "extends", "import", "super", "with",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VariableKind {
    Let,
    Const,
    Var,
    /// `using x = …` (ECMA-262 14.3.1): a `const`-like binding whose value is
    /// disposed when its scope is left.
    Using,
    /// `await using x = …` (ECMA-262 14.3.3): as `Using`, disposed asynchronously.
    AwaitUsing,
    /// The own name of a named function expression (ECMA-262 15.2.5 step 3,
    /// `CreateImmutableBinding(name, false)`): assignment throws only in strict
    /// code and is silently ignored in sloppy code.
    FunctionName,
}

impl VariableKind {
    /// Bindings that cannot be assigned: `const`, `using`, `await using`, and a
    /// named function expression's own name.
    pub(super) const fn is_immutable(self) -> bool {
        matches!(
            self,
            Self::Const | Self::Using | Self::AwaitUsing | Self::FunctionName
        )
    }

    /// `using` and `await using`, whose initial value becomes a disposable resource.
    pub(super) const fn is_disposable(self) -> bool {
        matches!(self, Self::Using | Self::AwaitUsing)
    }
}

/// What a function call does with its body (ECMA-262 §15.2-§15.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) enum FunctionKind {
    #[default]
    Normal,
    Async,
    Generator,
    AsyncGenerator,
}

impl FunctionKind {
    pub(super) const fn new(is_async: bool, is_generator: bool) -> Self {
        match (is_async, is_generator) {
            (false, false) => Self::Normal,
            (true, false) => Self::Async,
            (false, true) => Self::Generator,
            (true, true) => Self::AsyncGenerator,
        }
    }

    pub(super) const fn is_async(self) -> bool {
        matches!(self, Self::Async | Self::AsyncGenerator)
    }

    pub(super) const fn is_generator(self) -> bool {
        matches!(self, Self::Generator | Self::AsyncGenerator)
    }

    /// Whether calling the function runs its body as a coroutine.
    pub(super) const fn is_coroutine(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// Marker prefix flagging a parameter that carried a default initializer.
/// Neither marker character can appear in a lexer-produced identifier, so the
/// prefixed names stay unambiguous; [`super::runtime::eval`] strips them when
/// binding arguments and derives the spec `length` from their positions.
pub(super) const PARAMETER_DEFAULT_MARKER: char = '\u{2}';

/// Marker prefix flagging a rest parameter (`...rest`), which is always the
/// final parameter and never counts toward the spec `length`.
pub(super) const PARAMETER_REST_MARKER: char = '\u{1}';

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnaryOp {
    Not,
    Plus,
    Minus,
    Typeof,
    Delete,
    BitwiseNot,
    Void,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BinaryOp {
    Add,
    /// Joins a template literal's text with one substitution. It is not a
    /// source operator: a substitution converts with `ToString` (the string
    /// hint), where `+` uses the default hint.
    TemplateConcat,
    Subtract,
    Multiply,
    Exponentiate,
    Divide,
    Remainder,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    Instanceof,
    In,
    Equal,
    NotEqual,
    StrictEqual,
    StrictNotEqual,
    LogicalAnd,
    LogicalOr,
    /// `??`: short-circuiting nullish coalescing.
    Nullish,
    BitwiseAnd,
    BitwiseXor,
    BitwiseOr,
    LeftShift,
    RightShift,
    UnsignedRightShift,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CatchClause {
    /// `None` for the optional binding `catch { … }`. A name or a destructuring
    /// pattern (`catch ({ message })`) otherwise.
    pub parameter: Option<BindingTarget>,
    pub body: Vec<Statement>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum PropertyKey {
    /// A literal key, in property-key text form and shared across every
    /// evaluation of the enclosing literal: parsing allocates at most one
    /// reference-counted name, so each object/class definition only clones it.
    Static(PropertyNameKey),
    // Most keys are static. A computed key must not reserve room for
    // another entire expression in every object member.
    Computed(Box<Expr>),
    /// `#name`: a private class element.
    Private(String),
    Spread,
}

/// The role one class body element plays during class evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClassElementKind {
    Constructor,
    Method,
    Get,
    Set,
    Field,
    /// An accessor field backed by a fresh private storage slot.
    AutoAccessor,
    /// `static { ... }`: one or more statements run against the constructor.
    StaticBlock,
}

/// Immutable after parsing. Nested closures share code while retaining
/// separate execution environments and parameter bindings.
pub(super) type FunctionBody = Arc<[Statement]>;

/// One element of a class body: a method/accessor/constructor, a field with
/// an optional initializer, or a static initialization block.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ClassElement {
    pub key: PropertyKey,
    pub kind: ClassElementKind,
    pub is_static: bool,
    pub is_async: bool,
    pub is_generator: bool,
    pub parameters: Vec<String>,
    pub body: FunctionBody,
    pub initializer: Option<Expr>,
    pub offset: usize,
    /// The method's source text, from its first token after `static`.
    pub source: SourceSpan,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ObjectProperty {
    pub key: PropertyKey,
    pub value: Expr,
    /// Set for `get x()` / `set x(v)` members of an object literal; the
    /// value is the accessor function expression.
    pub accessor: Option<ObjectAccessorKind>,
    /// Set for the `{ x }` shorthand form. It is the only member shape that is
    /// *not* a `PropertyName : AssignmentExpression`, which matters for
    /// `__proto__`: `{ __proto__: base }` sets the prototype while
    /// `{ __proto__ }` installs an own data property.
    pub shorthand: bool,
    /// Set for the `{ x() {} }` method form, which is likewise not a
    /// `PropertyName : AssignmentExpression` and so also keeps `__proto__`
    /// an ordinary own property.
    pub method: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ObjectAccessorKind {
    Getter,
    Setter,
}

/// A binding position: either a plain name or a destructuring pattern.
///
/// A pattern cannot be flattened into an equivalent list of index or member
/// accesses, because an array pattern draws its values from the *iterator
/// protocol* rather than from indexed properties. `var [a] = map` reads the
/// map's first entry, not `map[0]`; `var [a] = someTypedArray` reads through
/// `@@iterator`; and a non-iterable source must throw rather than silently
/// produce `undefined`. The runtime walks the pattern itself for that reason.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum BindingPattern {
    Identifier(String),
    Object {
        properties: Vec<(PropertyKey, Self)>,
        rest: Option<Box<Self>>,
    },
    Array {
        elements: Vec<Option<Self>>,
        rest: Option<Box<Self>>,
    },
    Default {
        pattern: Box<Self>,
        value: Box<Expr>,
    },
}

/// What one declarator in a `var`/`let`/`const` list binds.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum BindingTarget {
    Name(String),
    Pattern(BindingPattern),
}

impl BindingTarget {
    pub(super) fn names(&self) -> Vec<String> {
        let mut names = Vec::new();
        match self {
            Self::Name(name) => names.push(name.clone()),
            Self::Pattern(pattern) => collect_binding_names(pattern, &mut names),
        }
        names
    }
}

pub(super) fn collect_binding_names(pattern: &BindingPattern, names: &mut Vec<String>) {
    match pattern {
        BindingPattern::Identifier(name) => names.push(name.clone()),
        BindingPattern::Object { properties, rest } => {
            for (_, pattern) in properties {
                collect_binding_names(pattern, names);
            }
            if let Some(rest) = rest {
                collect_binding_names(rest, names);
            }
        }
        BindingPattern::Array { elements, rest } => {
            for pattern in elements.iter().flatten() {
                collect_binding_names(pattern, names);
            }
            if let Some(rest) = rest {
                collect_binding_names(rest, names);
            }
        }
        BindingPattern::Default { pattern, .. } => collect_binding_names(pattern, names),
    }
}

/// Destructuring parameters have a temporary argument slot and are lowered
/// into binding statements after validating the body's directive prologue.
#[derive(Default)]
struct FormalParameters {
    names: Vec<String>,
    patterns: Vec<(usize, String, BindingPattern)>,
    markers: Vec<Statement>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Statement {
    Variable {
        kind: VariableKind,
        name: String,
        value: Option<Expr>,
        offset: usize,
    },
    VariableList {
        kind: VariableKind,
        declarations: Vec<(BindingTarget, Option<Expr>)>,
        offset: usize,
    },
    Function {
        name: String,
        parameters: Vec<String>,
        body: FunctionBody,
        offset: usize,
        kind: FunctionKind,
        strict: bool,
        /// Set on a sloppy block-level plain function whose name Annex B.3.2 gives a
        /// `var` binding: marked when its script or function body is parsed, or by
        /// the eval instantiation of a sloppy eval (B.3.2.3). Evaluating the
        /// declaration then copies its block binding's value to the variable
        /// environment.
        annex_b_var: bool,
        source: SourceSpan,
    },
    /// `class Name extends Base { ... }`, a lexical binding like `let`.
    Class {
        name: String,
        super_class: Option<Box<Expr>>,
        elements: Vec<ClassElement>,
        offset: usize,
        source: SourceSpan,
    },
    Return(Option<Expr>),
    Throw(Expr),
    Try {
        body: Vec<Statement>,
        catch: Option<CatchClause>,
        finally: Option<Vec<Statement>>,
        offset: usize,
    },
    If {
        condition: Expr,
        consequent: Box<Statement>,
        alternate: Option<Box<Statement>>,
        offset: usize,
    },
    Switch {
        expression: Expr,
        // Each clause may list several test expressions (`case a, b:`); an
        // empty test list is the `default` clause.
        cases: Vec<(Vec<Expr>, Vec<Statement>)>,
        offset: usize,
    },
    /// `with (object) body` (ECMA-262 14.11). Sloppy code only.
    With {
        object: Expr,
        body: Box<Statement>,
        offset: usize,
    },
    While {
        condition: Expr,
        body: Box<Statement>,
        offset: usize,
    },
    DoWhile {
        condition: Box<Expr>,
        body: Box<Statement>,
        offset: usize,
    },
    For {
        initializer: Option<Box<Statement>>,
        condition: Option<Expr>,
        update: Option<Expr>,
        body: Box<Statement>,
        offset: usize,
    },
    ForIn {
        kind: VariableKind,
        name: String,
        /// Actual lexical `BoundNames`, including names of a lowered pattern.
        head_tdz: Vec<String>,
        /// An assignment head is evaluated before the body with no completion value.
        head_assignment: Option<Box<Expr>>,
        iterable: Expr,
        body: Box<Statement>,
        offset: usize,
    },
    ForOf {
        kind: VariableKind,
        name: String,
        /// Actual lexical `BoundNames`, including names of a lowered pattern.
        head_tdz: Vec<String>,
        /// An assignment head is evaluated before the body with no completion value.
        head_assignment: Option<Box<Expr>>,
        iterable: Expr,
        body: Box<Statement>,
        offset: usize,
        /// `for await (… of …)`: iterate with the async iterator protocol.
        is_await: bool,
    },
    ForInExpr {
        target: Expr,
        iterable: Expr,
        body: Box<Statement>,
        offset: usize,
    },
    Labeled {
        label: String,
        body: Box<Statement>,
        offset: usize,
    },
    Break(Option<String>),
    Continue(Option<String>),
    Block(Vec<Statement>),
    Expression(Expr),
    /// Parser-internal marker recording a parameter's default initializer.
    /// The interpreter extracts these while creating the function (before
    /// any body statement runs) and evaluates them during parameter
    /// binding, so they never execute as ordinary statements.
    ParameterDefault {
        index: usize,
        value: Expr,
        offset: usize,
    },
    /// Parser-internal marker holding the lowered declaration of a destructuring
    /// parameter at position `index`. Like [`Statement::ParameterDefault`] it is
    /// extracted while the function is created: a call binds it straight after
    /// the argument for that position (ECMA-262 10.2.11 step 25), so a generator
    /// or async body never sees it and an invalid pattern throws at the call.
    ParameterPattern {
        index: usize,
        declarations: Vec<(BindingTarget, Option<Expr>)>,
        offset: usize,
    },
}

/// The source text of a function or class: the slice `start..end` of the whole
/// script or eval text it was parsed from (ECMA-262 20.2.3.5 `Function.prototype.toString`).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SourceSpan {
    pub(super) text: Arc<str>,
    surrogates: Option<Arc<[(usize, u16)]>>,
    pub(super) start: usize,
    pub(super) end: usize,
}

impl SourceSpan {
    /// The spanned text, or nothing when the offsets do not describe a slice.
    pub(super) fn as_str(&self) -> &str {
        self.text.get(self.start..self.end).unwrap_or("")
    }

    pub(super) fn as_js_string(&self) -> JsString {
        if let Some(surrogates) = &self.surrogates {
            if self.text.get(self.start..self.end).is_none() {
                return JsString::default();
            }
            source_units(&self.text, surrogates, self.start, self.end)
        } else {
            JsString::from(self.as_str())
        }
    }
}

/// Builds a member reference for `object[property]`. A literal property key is
/// constant and has no side effects, so fold it into a plain `Member` with the
/// property-key text computed once here: every evaluation then reads the key
/// directly instead of evaluating a literal, converting it through
/// `ToPropertyKey` and allocating a key string (bracket notation is ubiquitous
/// in generated and obfuscated bundles).
fn computed_member(object: Expr, property: Expr, offset: usize) -> Expr {
    if let Some(key) = static_property_key(&property) {
        return Expr::Member {
            object: Box::new(object),
            property: key,
            offset,
        };
    }
    Expr::ComputedMember {
        object: Box::new(object),
        property: Box::new(property),
        offset,
    }
}

/// The property-key text of a literal expression, if it is one. Uses the same
/// `JsString::to_key` form the runtime uses for computed keys, so lone
/// surrogates and escaped characters cannot collide with ordinary text.
fn static_property_key(expression: &Expr) -> Option<String> {
    let Expr::Literal(value) = expression else {
        return None;
    };
    match value {
        JsValue::String(text) => Some(text.to_key()),
        JsValue::Number(_) | JsValue::Boolean(_) | JsValue::Null | JsValue::BigInt(_) => {
            Some(value.to_js_string().to_key())
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Expr {
    Literal(JsValue),
    /// An elision in an array literal or pattern (`[1, , 2]`): a hole, which
    /// occupies an index without creating a property.
    Elision,
    RegexLiteral {
        pattern: JsString,
        flags: String,
        offset: usize,
    },
    This,
    Identifier(String),
    // Store source spans out of line for these uncommon variants. Every
    // identifier, number and binary operand shares the same enum width.
    Function {
        name: Option<String>,
        parameters: Box<[String]>,
        body: FunctionBody,
        offset: usize,
        kind: FunctionKind,
        strict: bool,
        source: Box<SourceSpan>,
    },
    Arrow {
        parameters: Box<[String]>,
        body: FunctionBody,
        offset: usize,
        is_async: bool,
        strict: bool,
        source: Box<SourceSpan>,
    },
    /// `yield`, `yield value`, `yield* iterable`.
    Yield {
        argument: Option<Box<Self>>,
        delegate: bool,
        offset: usize,
    },
    /// `await operand`.
    Await(Box<Self>),
    /// `class [Name] [extends Base] { ... }` as an expression.
    Class {
        name: Option<String>,
        super_class: Option<Box<Expr>>,
        elements: Vec<ClassElement>,
        offset: usize,
        source: Box<SourceSpan>,
    },
    /// `super.name` inside a method: a property reference with the current
    /// receiver as its get/set receiver.
    SuperMember {
        property: String,
        offset: usize,
    },
    /// `super[expression]`.
    SuperComputedMember {
        property: Box<Self>,
        offset: usize,
    },
    /// `super(...)` inside a derived constructor.
    SuperCall {
        arguments: Vec<Self>,
        offset: usize,
    },
    /// `new.target`.
    NewTarget,
    /// `object.#name`.
    PrivateMember {
        object: Box<Self>,
        name: String,
        offset: usize,
    },
    /// `#name in object`.
    PrivateIn {
        name: String,
        object: Box<Self>,
        offset: usize,
    },
    // A trailing comma is valid after spread in literals but illegal after
    // rest when the same syntax becomes a destructuring assignment target.
    Object {
        properties: Vec<ObjectProperty>,
        trailing_comma: bool,
    },
    Array {
        elements: Vec<Self>,
        trailing_comma: bool,
    },
    Spread(Box<Self>),
    Unary {
        operator: UnaryOp,
        operand: Box<Self>,
        offset: usize,
    },
    Binary {
        operator: BinaryOp,
        left: Box<Self>,
        right: Box<Self>,
        offset: usize,
    },
    Conditional {
        condition: Box<Self>,
        consequent: Box<Self>,
        alternate: Box<Self>,
        offset: usize,
    },
    Update {
        target: Box<Self>,
        operator: BinaryOp,
        prefix: bool,
        offset: usize,
    },
    Member {
        object: Box<Self>,
        property: String,
        offset: usize,
    },
    ComputedMember {
        object: Box<Self>,
        property: Box<Self>,
        offset: usize,
    },
    New {
        constructor: Box<Self>,
        arguments: Vec<Self>,
        offset: usize,
    },
    Call {
        callee: Box<Self>,
        arguments: Vec<Self>,
        offset: usize,
        /// The call's source text is strict mode code. A call of the intrinsic
        /// `eval` through a bare identifier is a direct eval, and this flag is
        /// its `strictCaller` (ECMA-262 13.3.6.1).
        strict: bool,
    },
    /// `` tag`a${x}b` ``: the tag receives a template object followed by the
    /// substitution values, so it is not the same call shape as
    /// `Expr::Call` even though both end in a call.
    TaggedTemplate {
        tag: Box<Self>,
        /// Parse-node identity: clones of this expression share the same
        /// site, independently parsed/evaluated source does not.
        site: Arc<()>,
        /// The `(cooked, raw)` pairs, always `substitutions + 1` of them.
        /// Invalid escapes produce undefined cooked values only if tagged.
        quasis: Vec<(Option<JsString>, JsString)>,
        expressions: Vec<Self>,
        offset: usize,
    },
    Assignment {
        target: Box<Self>,
        value: Box<Self>,
        offset: usize,
        /// The target was written in parentheses. `(f) = function() {}` does
        /// not name the function, because a parenthesized target is not an
        /// `IdentifierReference` (ECMA-262 13.15.2).
        parenthesized_target: bool,
    },
    CompoundAssignment {
        target: Box<Self>,
        operator: BinaryOp,
        value: Box<Self>,
        offset: usize,
    },
    /// `target &&= value`, `target ||= value`, `target ??= value`: the
    /// operator's short-circuit decision chooses whether the write happens.
    LogicalAssignment {
        target: Box<Self>,
        operator: BinaryOp,
        value: Box<Self>,
        offset: usize,
    },
    Sequence(Vec<Self>),
    /// The extent of an optional chain (`a?.b.c(d)`): a nullish base reached
    /// at an [`Self::OptionalGuard`] inside ends the whole chain with
    /// `undefined`.
    OptionalChain(Box<Self>),
    /// The `?.` itself: evaluates its operand and short-circuits the
    /// enclosing [`Self::OptionalChain`] when the value is `null`/`undefined`.
    OptionalGuard(Box<Self>),
}

pub(super) fn parse(
    source: Arc<str>,
    tokens: Tokens<'_>,
    limits: &RuntimeLimits,
) -> Result<(Vec<Statement>, bool), JsError> {
    Parser::new(source, tokens, limits).program()
}

/// `CreateDynamicFunction` parses the supplied parameters and body as distinct
/// grammar regions. The synthesized source retains their exact delimiters;
/// comments, literals or nested constructs may not consume those delimiters.
pub(super) fn parse_dynamic_function(
    source: Arc<str>,
    tokens: Tokens<'_>,
    limits: &RuntimeLimits,
    parameters_end: usize,
    body_end: usize,
) -> Result<(Vec<Statement>, bool), JsError> {
    let mut parser = Parser::new(source, tokens, limits);
    parser.dynamic_boundaries = Some((parameters_end, body_end));
    parser.program()
}

/// Parse a module body: `import`/`export` become tables in the returned
/// [`ModuleInfo`] and the declarations they wrap stay in the statement list.
pub(super) fn parse_module(
    source: Arc<str>,
    tokens: Tokens<'_>,
    limits: &RuntimeLimits,
) -> Result<(Vec<Statement>, ModuleInfo), JsError> {
    let mut parser = Parser::new(source, tokens, limits);
    parser.module = Some(ModuleInfo::default());
    // Top-level `await` is part of the module grammar (ECMA-262 §16.2).
    parser.in_async = true;
    // Module code is always strict (ECMA-262 11.2.2).
    parser.strict = true;
    let statements = parser.statement_list(false)?;
    // A module's top-level function declarations are lexical, not var-scoped as
    // a script's are (ECMA-262 16.2.1.1), and its whole body is strict code.
    validate_declaration_conflicts(&statements, false, true)?;
    validate_strict_statements(&statements)?;
    let info = parser.module.take().unwrap_or_default();
    validate_module_names(&statements, &info)?;
    Ok((statements, info))
}

/// What the code around a direct `eval` lets its eval code use (ECMA-262
/// 19.2.1.1 steps 5 to 7 and `AllPrivateIdentifiersValid`). An indirect eval
/// passes the default, which allows none of it.
#[derive(Clone, Debug, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent early-error context of the eval code"
)]
pub(super) struct EvalContext {
    /// `strictCaller`: the calling code is strict mode code.
    pub(super) strict: bool,
    /// `new.target` is allowed (`inFunction`).
    pub(super) new_target: bool,
    /// `super.name` is allowed (`inMethod`).
    pub(super) super_property: bool,
    /// `super()` is allowed (`inDerivedConstructor`).
    pub(super) super_call: bool,
    /// `arguments` is an early error (`inClassFieldInitializer`).
    pub(super) class_field_initializer: bool,
    /// The private names the enclosing class bodies declare.
    pub(super) private_names: Vec<String>,
}

/// Parse eval code as a Script (ECMA-262 19.2.1.1 `PerformEval` step 8). Returns
/// the statements and whether the eval code is strict: strict when the caller
/// is, or when its own directive prologue says so.
pub(super) fn parse_eval(
    source: Arc<str>,
    tokens: Tokens<'_>,
    limits: &RuntimeLimits,
    context: &EvalContext,
) -> Result<(Vec<Statement>, bool), JsError> {
    let mut parser = Parser::new(source, tokens, limits);
    parser.new_target_allowed = context.new_target;
    parser.super_property_allowed = context.super_property;
    parser.super_call_allowed = context.super_call;
    parser.strict = context.strict || parser.prologue_is_strict(parser.cursor)?;
    let strict = parser.strict;
    // Private names resolve through the enclosing class bodies, which this parse
    // does not contain. The bottom entry collects every reference that no class
    // body in the eval code declares; they must name an enclosing private name.
    parser.private_references.push(Vec::new());
    let statements = parser.statement_list(false)?;
    let unresolved = parser.private_references.pop().unwrap_or_default();
    if let Some((name, offset)) = unresolved
        .into_iter()
        .find(|(name, _)| !context.private_names.contains(name))
    {
        return Err(JsError::syntax(
            format!("private name #{name} is not declared in an enclosing class"),
            offset,
        ));
    }
    validate_declaration_conflicts(&statements, true, strict)?;
    if strict {
        validate_strict_statements(&statements)?;
    }
    if context.class_field_initializer
        && statements
            .iter()
            .any(|statement| statement_reaches(statement, is_arguments_reference))
    {
        return Err(JsError::syntax(
            "'arguments' is not allowed in a class field initializer",
            0,
        ));
    }
    Ok((statements, strict))
}

/// True for `import(...)`, `import.defer(...)` and `import.source(...)`. These
/// calls are not `MemberExpressions`, so `new` cannot apply to them.
fn is_import_call(expression: &Expr) -> bool {
    let Expr::Call { callee, .. } = expression else {
        return false;
    };
    match callee.as_ref() {
        Expr::Identifier(name) => name == "import",
        Expr::Member { object, .. } => {
            matches!(object.as_ref(), Expr::Identifier(name) if name == "import")
        }
        _ => false,
    }
}

/// The grammatical position a sub-statement occupies. Only a plain function
/// declaration can be a statement at all, and then only as an `if` clause or a
/// label body (ECMA-262 Annex B.3.2, B.3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyPosition {
    IfClause,
    LoopBody,
    LabelBody,
}

/// Whether a statement is a declaration that the position does not admit.
/// Labels are looked through: `while (x) l: function f() {}` is refused, since
/// the labelled function is the loop's body (`IsLabelledFunction`).
fn is_refused_body(statement: &Statement, position: BodyPosition) -> bool {
    let mut innermost = statement;
    let mut labelled = false;
    while let Statement::Labeled { body, .. } = innermost {
        labelled = true;
        innermost = body;
    }
    match innermost {
        Statement::Variable { kind, .. } | Statement::VariableList { kind, .. } => {
            *kind != VariableKind::Var
        }
        Statement::Class { .. } => true,
        Statement::Function { kind, .. } => match position {
            BodyPosition::LoopBody => true,
            BodyPosition::IfClause => labelled || *kind != FunctionKind::Normal,
            BodyPosition::LabelBody => *kind != FunctionKind::Normal,
        },
        _ => false,
    }
}

/// Whether the token after a class modifier keyword (`get`, `set`, `async`,
/// `static`) lets it act as a modifier instead of an element name. A name
/// followed by `(`/`=`/`;`/`}` (or nothing) is an ordinary element.
fn class_modifier_follows(next: Option<&Token>) -> bool {
    next.is_some_and(|token| {
        !matches!(
            token.kind,
            TokenKind::LeftParen | TokenKind::Equal | TokenKind::Semicolon | TokenKind::RightBrace
        )
    })
}

/// The name a function built from a property key carries. A computed key has
/// no static name; the runtime names it from the evaluated key.
fn static_key_name(key: &PropertyKey) -> Option<String> {
    match key {
        PropertyKey::Static(name) => Some(name.as_str().to_owned()),
        _ => None,
    }
}

/// Class-body early errors (ECMA-262 §15.7.1): at most one constructor, no
/// field named `constructor`, no static element named `prototype`, no
/// private name `#constructor`, and no duplicate private names.
fn validate_class_elements(elements: &[ClassElement]) -> Result<(), JsError> {
    let mut constructors = 0usize;
    // Private name -> the kinds (and staticness) already declared under it; a
    // getter/setter pair with matching staticness may share one name, anything
    // else is a duplicate.
    let mut private_kinds: BTreeMap<String, Vec<(ClassElementKind, bool)>> = BTreeMap::new();
    for element in elements {
        if let PropertyKey::Private(name) = &element.key {
            if name == "constructor" {
                return Err(JsError::syntax(
                    "private name #constructor is invalid",
                    element.offset,
                ));
            }
            let kinds = private_kinds.entry(name.clone()).or_default();
            let paired = kinds.len() == 1
                && kinds[0].1 == element.is_static
                && matches!(
                    (kinds[0].0, element.kind),
                    (ClassElementKind::Get, ClassElementKind::Set)
                        | (ClassElementKind::Set, ClassElementKind::Get)
                );
            if !paired && !kinds.is_empty() {
                return Err(JsError::syntax(
                    format!("private name #{name} is declared twice"),
                    element.offset,
                ));
            }
            kinds.push((element.kind, element.is_static));
        }
        match (element.kind, element.is_static) {
            (ClassElementKind::Constructor, false) => {
                constructors += 1;
                if constructors > 1 {
                    return Err(JsError::syntax(
                        "class may only have one constructor",
                        element.offset,
                    ));
                }
                if element.is_async || element.is_generator {
                    return Err(JsError::syntax(
                        "class constructor may not be an async or generator method",
                        element.offset,
                    ));
                }
            }
            (_, false) => {
                if matches!(
                    &element.key,
                    PropertyKey::Static(name) if name.as_str() == "constructor"
                ) && matches!(
                    element.kind,
                    ClassElementKind::Field
                        | ClassElementKind::AutoAccessor
                        | ClassElementKind::Get
                        | ClassElementKind::Set
                ) {
                    return Err(JsError::syntax(
                        "class may not have a field or accessor named constructor",
                        element.offset,
                    ));
                }
            }
            (_, true) => {
                if matches!(&element.key, PropertyKey::Static(name) if name.as_str() == "prototype")
                {
                    return Err(JsError::syntax(
                        "static class element may not be named prototype",
                        element.offset,
                    ));
                }
                if matches!(
                    element.kind,
                    ClassElementKind::Field | ClassElementKind::AutoAccessor
                ) && matches!(&element.key, PropertyKey::Static(name) if name.as_str() == "constructor")
                {
                    return Err(JsError::syntax(
                        "static class field may not be named constructor",
                        element.offset,
                    ));
                }
            }
        }
        if let Some(initializer) = &element.initializer {
            if reaches_in_context(initializer, is_arguments_reference) {
                return Err(JsError::syntax(
                    "'arguments' is not allowed in a class field initializer",
                    element.offset,
                ));
            }
            if reaches_in_context(initializer, is_super_call) {
                return Err(JsError::syntax(
                    "'super()' is not allowed in a class field initializer",
                    element.offset,
                ));
            }
        }
    }
    Ok(())
}

fn is_arguments_reference(expression: &Expr) -> bool {
    matches!(expression, Expr::Identifier(name) if name == "arguments")
}

/// Whether a function body can reach its own arguments object: it names
/// `arguments`, or `eval` whose direct call may name it, in the body's own
/// context. Nested ordinary functions have their own `arguments`, so they are
/// not searched. Parameter defaults and destructuring are part of `body`.
pub(crate) fn body_observes_arguments(body: &[Statement]) -> bool {
    body.iter()
        .any(|statement| statement_reaches(statement, is_arguments_or_eval))
}

/// Names that may be looked up from a closure after this invocation returns.
/// A shadowing declaration can only make this set larger. Walk the body and
/// its closures separately so that a temporary read by the body itself does
/// not keep the temporary alive for the lifetime of the closures.
///
/// Dynamic lookup, class code and excessively large functions keep the full
/// environment. The budget bounds analysis work on deeply nested bundles.
pub(super) fn closure_references(body: &[Statement]) -> Option<BTreeSet<&str>> {
    let mut references = BTreeSet::new();
    let mut statements = Vec::new();
    let mut expressions = Vec::new();
    let mut nested = Vec::new();
    let mut remaining = 2048_usize;
    statements.extend(body);
    for inside_closure in [false, true] {
        statements.append(&mut nested);
        while !statements.is_empty() || !expressions.is_empty() {
            remaining = remaining.checked_sub(1)?;
            if let Some(statement) = statements.pop() {
                match statement {
                    Statement::Function { body, .. } => {
                        if inside_closure {
                            statements.extend(body.iter());
                        } else {
                            nested.extend(body.iter());
                        }
                        continue;
                    }
                    Statement::With { .. } | Statement::Class { .. } => return None,
                    Statement::ForIn { name, .. } | Statement::ForOf { name, .. }
                        if inside_closure =>
                    {
                        references.insert(name.as_str());
                    }
                    _ => {}
                }
                push_statement_parts(statement, &mut expressions, &mut statements);
            } else if let Some(expression) = expressions.pop() {
                match expression {
                    Expr::Identifier(name) if name == "eval" => return None,
                    Expr::Identifier(name) if inside_closure => {
                        references.insert(name.as_str());
                    }
                    Expr::Function { body, .. } | Expr::Arrow { body, .. } => {
                        if inside_closure {
                            statements.extend(body.iter());
                        } else {
                            nested.extend(body.iter());
                        }
                        continue;
                    }
                    Expr::Class { .. } => return None,
                    _ => {}
                }
                push_expression_parts(expression, &mut expressions, &mut statements);
            }
        }
    }
    Some(references)
}

fn is_arguments_or_eval(expression: &Expr) -> bool {
    matches!(expression, Expr::Identifier(name) if name == "arguments" || name == "eval")
}

fn is_super_call(expression: &Expr) -> bool {
    matches!(expression, Expr::SuperCall { .. })
}

/// Whether `predicate` holds for `expression` or for a part of it that runs in
/// the same function context: arrow function bodies do, while ordinary function
/// bodies and class element bodies bring their own `arguments`, `super` and
/// `this`. A nested class's heritage and computed keys run in this context.
fn reaches_in_context(expression: &Expr, predicate: fn(&Expr) -> bool) -> bool {
    if predicate(expression) {
        return true;
    }
    let mut expressions = Vec::new();
    let mut statements = Vec::new();
    push_expression_parts(expression, &mut expressions, &mut statements);
    expressions
        .into_iter()
        .any(|part| reaches_in_context(part, predicate))
        || statements
            .into_iter()
            .any(|statement| statement_reaches(statement, predicate))
}

/// An `await` used as a name in an async arrow head: an identifier reference, or
/// an arrow whose parameter is named `await` (ECMA-262 15.9.1).
fn is_await_reference(expression: &Expr) -> bool {
    match expression {
        Expr::Identifier(name) => name == "await",
        Expr::Arrow { parameters, .. } => parameters
            .iter()
            .any(|parameter| parameter_binding_name(parameter) == "await"),
        _ => false,
    }
}

fn statement_reaches(statement: &Statement, predicate: fn(&Expr) -> bool) -> bool {
    let mut expressions = Vec::new();
    let mut statements = Vec::new();
    push_statement_parts(statement, &mut expressions, &mut statements);
    expressions
        .into_iter()
        .any(|part| reaches_in_context(part, predicate))
        || statements
            .into_iter()
            .any(|statement| statement_reaches(statement, predicate))
}

/// The direct subexpressions and substatements of an expression that stay in
/// the enclosing function context (see [`reaches_in_context`]).
fn push_expression_parts<'a>(
    expression: &'a Expr,
    expressions: &mut Vec<&'a Expr>,
    statements: &mut Vec<&'a Statement>,
) {
    match expression {
        Expr::Literal(_)
        | Expr::Elision
        | Expr::RegexLiteral { .. }
        | Expr::This
        | Expr::Identifier(_)
        | Expr::Function { .. }
        | Expr::SuperMember { .. }
        | Expr::NewTarget => {}
        Expr::Arrow { body, .. } => statements.extend(body.iter()),
        Expr::Class {
            super_class,
            elements,
            ..
        } => {
            expressions.extend(super_class.as_deref());
            push_class_key_parts(elements, expressions);
        }
        Expr::Yield { argument, .. } => expressions.extend(argument.as_deref()),
        Expr::Await(operand)
        | Expr::Spread(operand)
        | Expr::OptionalChain(operand)
        | Expr::OptionalGuard(operand)
        | Expr::Unary { operand, .. }
        | Expr::Member {
            object: operand, ..
        }
        | Expr::PrivateMember {
            object: operand, ..
        }
        | Expr::PrivateIn {
            object: operand, ..
        }
        | Expr::Update {
            target: operand, ..
        } => expressions.push(operand),
        Expr::SuperComputedMember { property, .. } => expressions.push(property),
        Expr::SuperCall { arguments, .. } => expressions.extend(arguments.iter()),
        Expr::Object { properties, .. } => {
            for property in properties {
                if let PropertyKey::Computed(key) = &property.key {
                    expressions.push(key);
                }
                expressions.push(&property.value);
            }
        }
        Expr::Array {
            elements: items, ..
        }
        | Expr::Sequence(items) => expressions.extend(items.iter()),
        Expr::Binary { left, right, .. } => {
            expressions.push(left);
            expressions.push(right);
        }
        Expr::Conditional {
            condition,
            consequent,
            alternate,
            ..
        } => {
            expressions.push(condition);
            expressions.push(consequent);
            expressions.push(alternate);
        }
        Expr::ComputedMember {
            object, property, ..
        } => {
            expressions.push(object);
            expressions.push(property);
        }
        Expr::New {
            constructor: callee,
            arguments,
            ..
        }
        | Expr::Call {
            callee, arguments, ..
        } => {
            expressions.push(callee);
            expressions.extend(arguments.iter());
        }
        Expr::TaggedTemplate {
            tag,
            expressions: substitutions,
            ..
        } => {
            expressions.push(tag);
            expressions.extend(substitutions.iter());
        }
        Expr::Assignment { target, value, .. }
        | Expr::CompoundAssignment { target, value, .. }
        | Expr::LogicalAssignment { target, value, .. } => {
            expressions.push(target);
            expressions.push(value);
        }
    }
}

/// Keys of a nested class's elements are evaluated in the enclosing context.
fn push_class_key_parts<'a>(elements: &'a [ClassElement], expressions: &mut Vec<&'a Expr>) {
    for element in elements {
        if let PropertyKey::Computed(key) = &element.key {
            expressions.push(key);
        }
    }
}

/// The subexpressions and substatements of a statement that stay in the
/// enclosing function context (see [`reaches_in_context`]).
fn push_statement_parts<'a>(
    statement: &'a Statement,
    expressions: &mut Vec<&'a Expr>,
    statements: &mut Vec<&'a Statement>,
) {
    match statement {
        Statement::Variable { value, .. } => expressions.extend(value.as_ref()),
        Statement::VariableList { declarations, .. }
        | Statement::ParameterPattern { declarations, .. } => {
            for (target, value) in declarations {
                expressions.extend(value.as_ref());
                if let BindingTarget::Pattern(pattern) = target {
                    push_pattern_parts(pattern, expressions);
                }
            }
        }
        Statement::With { object, body, .. } => {
            expressions.push(object);
            statements.push(body);
        }
        Statement::Function { .. } | Statement::Break(_) | Statement::Continue(_) => {}
        Statement::Class {
            super_class,
            elements,
            ..
        } => {
            expressions.extend(super_class.as_deref());
            push_class_key_parts(elements, expressions);
        }
        Statement::Return(value) => expressions.extend(value.as_ref()),
        Statement::Throw(value) | Statement::Expression(value) => expressions.push(value),
        Statement::ParameterDefault { value, .. } => expressions.push(value),
        Statement::Try {
            body,
            catch,
            finally,
            ..
        } => {
            statements.extend(body.iter());
            if let Some(catch) = catch {
                if let Some(BindingTarget::Pattern(pattern)) = &catch.parameter {
                    push_pattern_parts(pattern, expressions);
                }
                statements.extend(catch.body.iter());
            }
            statements.extend(finally.iter().flatten());
        }
        Statement::If {
            condition,
            consequent,
            alternate,
            ..
        } => {
            expressions.push(condition);
            statements.push(consequent);
            statements.extend(alternate.as_deref());
        }
        Statement::Switch {
            expression, cases, ..
        } => {
            expressions.push(expression);
            for (tests, body) in cases {
                expressions.extend(tests.iter());
                statements.extend(body.iter());
            }
        }
        Statement::While {
            condition, body, ..
        } => {
            expressions.push(condition);
            statements.push(body);
        }
        Statement::DoWhile {
            condition, body, ..
        } => {
            expressions.push(condition);
            statements.push(body);
        }
        Statement::For {
            initializer,
            condition,
            update,
            body,
            ..
        } => {
            statements.extend(initializer.as_deref());
            expressions.extend(condition.as_ref());
            expressions.extend(update.as_ref());
            statements.push(body);
        }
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
            expressions.extend(head_assignment.as_deref());
            expressions.push(iterable);
            statements.push(body);
        }
        Statement::ForInExpr {
            target,
            iterable,
            body,
            ..
        } => {
            expressions.push(target);
            expressions.push(iterable);
            statements.push(body);
        }
        Statement::Labeled { body, .. } => statements.push(body),
        Statement::Block(body) => statements.extend(body.iter()),
    }
}

/// Default values and computed keys inside a binding pattern.
fn push_pattern_parts<'a>(pattern: &'a BindingPattern, expressions: &mut Vec<&'a Expr>) {
    match pattern {
        BindingPattern::Identifier(_) => {}
        BindingPattern::Object { properties, rest } => {
            for (key, nested) in properties {
                if let PropertyKey::Computed(key) = key {
                    expressions.push(key);
                }
                push_pattern_parts(nested, expressions);
            }
            if let Some(rest) = rest {
                push_pattern_parts(rest, expressions);
            }
        }
        BindingPattern::Array { elements, rest } => {
            for nested in elements.iter().flatten() {
                push_pattern_parts(nested, expressions);
            }
            if let Some(rest) = rest {
                push_pattern_parts(rest, expressions);
            }
        }
        BindingPattern::Default { pattern, value } => {
            expressions.push(value);
            push_pattern_parts(pattern, expressions);
        }
    }
}

impl<'src> Parser<'src> {
    fn new(source: Arc<str>, tokens: Tokens<'src>, limits: &RuntimeLimits) -> Self {
        Self {
            source,
            surrogates: tokens.surrogates.clone(),
            tokens,
            cursor: 0,
            previous_offset: 0,
            statement_count: 0,
            max_statements: limits.max_statements,
            function_depth: 0,
            loop_depth: 0,
            switch_depth: 0,
            private_references: Vec::new(),
            no_in: false,
            module: None,
            in_async: false,
            in_generator: false,
            in_parameters: false,
            super_property_allowed: false,
            super_call_allowed: false,
            new_target_allowed: false,
            labels: Vec::new(),
            static_block: false,
            static_block_await: false,
            strict: false,
            pattern_candidate: false,
            pending_covers: 0,
            dynamic_boundaries: None,
        }
    }
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent grammar context (no_in, async, generator, parameters, strict, ...)"
)]
struct Parser<'src> {
    /// The whole text being parsed. A function or class keeps the slice of it
    /// that it spans, for `Function.prototype.toString`.
    source: Arc<str>,
    surrogates: Option<Arc<[(usize, u16)]>>,
    previous_offset: usize,
    tokens: Tokens<'src>,
    cursor: usize,
    statement_count: usize,
    max_statements: usize,
    function_depth: usize,
    loop_depth: usize,
    switch_depth: usize,
    /// One entry per class body being parsed (innermost last), listing the
    /// `#name` references written in it that no declaration has resolved yet.
    /// A reference is valid only when some enclosing class body declares the
    /// name (ECMA-262 `AllPrivateNamesValid`), whatever order they appear in.
    private_references: Vec<Vec<(String, usize)>>,
    /// While set, `in` is not treated as a binary operator (for-heads).
    no_in: bool,
    /// Present while parsing a module; collects its import/export tables.
    module: Option<ModuleInfo>,
    /// Whether the function being parsed is async (`await` is an operator) or
    /// a generator (`yield` is an operator). Outside both, they are ordinary
    /// identifiers.
    in_async: bool,
    in_generator: bool,
    /// Set while the formal parameters of a function are parsed. A `YieldExpression`
    /// or `AwaitExpression` there is an early error (ECMA-262 15.5.1, 15.8.1).
    in_parameters: bool,
    /// `super.name` and `super[expression]` are valid: inside a method, a class
    /// field initializer, or a static block, and in arrows nested in them
    /// (ECMA-262 13.3.7.1).
    super_property_allowed: bool,
    /// `super(...)` is valid only in the constructor of a derived class, and in
    /// arrows nested in it (ECMA-262 13.3.7.1, 15.7.1).
    super_call_allowed: bool,
    /// `new.target` is valid in an ordinary function, a class field initializer or
    /// a static block, and in arrows nested in them, since an arrow has no
    /// `new.target` of its own (ECMA-262 13.3.12.1).
    new_target_allowed: bool,
    /// The labels enclosing the statement being parsed, innermost last, with
    /// whether each labels an iteration statement (`break`/`continue` targets).
    labels: Vec<(String, bool)>,
    /// Inside a class static block, where `arguments` is not an identifier
    /// reference (ECMA-262 15.7.1). Arrows keep the restriction; functions drop it.
    static_block: bool,
    /// Inside a class static block's `await` restriction, which arrow parameters
    /// keep but arrow bodies do not (ECMA-262 15.7.1, 15.3).
    static_block_await: bool,
    /// Whether the code being parsed is strict: a `"use strict"` directive
    /// is in force in an enclosing program or function body. `with` is an
    /// early error there (ECMA-262 14.11.1), and it must be known while the
    /// body is parsed because the directive comes before the `with`.
    strict: bool,
    /// Set by an array element, a spread, an object property value or a
    /// for-head left side just before it calls `assignment`: the expression may
    /// still become an assignment pattern, so a `{ name = value }` inside it is
    /// not yet an error. Duplicate static prototype setters are likewise
    /// allowed only if the object is reinterpreted as an assignment pattern.
    /// `assignment` consumes the flag on entry.
    pattern_candidate: bool,
    /// Count of `{ name = value }` (`CoverInitializedName`) and duplicate
    /// static `__proto__: value` members parsed but not yet resolved by an `=`
    /// that makes them a pattern. An expression's own unresolved members are
    /// the difference of this count across its parse.
    pending_covers: usize,
    /// Byte positions of the supplied dynamic function's synthesized closing
    /// delimiters. Consumed by the outer function tail, never nested functions.
    dynamic_boundaries: Option<(usize, usize)>,
}

impl<'src> Parser<'src> {
    /// Parse a classic script and report whether its code is strict (its own
    /// directive prologue opens with `"use strict"`).
    fn program(mut self) -> Result<(Vec<Statement>, bool), JsError> {
        self.strict = self.prologue_is_strict(self.cursor)?;
        let strict = self.strict;
        let mut statements = self.statement_list(false)?;
        validate_declaration_conflicts(&statements, true, strict)?;
        if has_use_strict_directive(&statements) {
            validate_strict_statements(&statements)?;
        }
        // Annex B.3.2.2: whether each hoisted name gets its var binding is decided
        // at instantiation, once the global environment is known.
        if !strict {
            annex_b::mark_block_functions(&mut statements, &mut |_| true);
        }
        Ok((statements, strict))
    }

    fn statement_list(&mut self, until_right_brace: bool) -> Result<Vec<Statement>, JsError> {
        let mut statements = Vec::new();
        // Only the top level of a module admits import and export declarations
        // (ECMA-262 16.2.1.1); a list closed by `}` is a nested statement list.
        let top_level = !until_right_brace;
        while !self.at(&TokenKind::Eof) && (!until_right_brace || !self.at(&TokenKind::RightBrace))
        {
            self.reserve_statement()?;
            // A Script's top level has no block scope to dispose its resources, so
            // `using` is an early error there (ECMA-262 14.3.1.1); a module's is not.
            if top_level && self.module.is_none() && self.using_declaration_start(false).is_some() {
                return Err(
                    self.error("using declaration is not allowed at the top level of a script")
                );
            }
            if top_level && self.at_module_declaration() {
                statements.push(self.module_declaration()?);
            } else {
                statements.push(self.statement()?);
            }
            // Source spans can still look back one token after a nested
            // statement list returns. No production rewinds the cursor.
            self.tokens.discard_before(self.cursor.saturating_sub(1));
        }
        if until_right_brace && self.at(&TokenKind::Eof) {
            return Err(self.error("unterminated block statement"));
        }
        Ok(statements)
    }

    /// True at `import` or `export` that begins a declaration. `import(...)`,
    /// `import.meta` and similar expressions are not declarations.
    fn at_import_or_export_keyword(&self) -> bool {
        matches!(&self.current().kind, TokenKind::Identifier(name) if name == "import" || name == "export")
            && !matches!(
                self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                Some(TokenKind::Dot | TokenKind::LeftParen)
            )
    }

    /// True at a module-level import or export declaration at the top level of a
    /// module. Scripts keep their existing treatment of these keywords.
    fn at_module_declaration(&self) -> bool {
        self.module.is_some() && self.at_import_or_export_keyword()
    }

    fn reserve_statement(&mut self) -> Result<(), JsError> {
        if self.statement_count >= self.max_statements {
            return Err(JsError::new(
                JsErrorKind::ResourceLimit,
                format!("script exceeds the {} statement limit", self.max_statements),
                Some(self.current().offset),
            ));
        }
        self.statement_count = self.statement_count.saturating_add(1);
        Ok(())
    }

    /// A statement that sits where only a `Statement` is grammatical, not a
    /// `StatementListItem`: the clause of an `if`, a loop body, or a label body.
    fn statement_in(&mut self, position: BodyPosition) -> Result<Statement, JsError> {
        // ExpressionStatement excludes `let [` (ECMA-262 14.5), and `let` then a
        // binding on the same line is a declaration. A line break after `let`
        // ends the statement (ASI), leaving `let` as an expression of its own.
        if self.at(&TokenKind::Let) {
            let next = self.tokens.get(self.cursor + 1);
            if next.is_some_and(|next| matches!(next.kind, TokenKind::LeftBracket)) {
                return Err(self.error("'let [' is not allowed in statement position"));
            }
            if let Some(next) = next
                && matches!(next.kind, TokenKind::Identifier(_) | TokenKind::LeftBrace)
            {
                if !next.after_newline || self.strict {
                    return Err(self.error("declaration is not allowed in statement position"));
                }
                self.advance();
                self.end_statement()?;
                return Ok(Statement::Expression(Expr::Identifier("let".to_owned())));
            }
        }
        let statement = self.statement()?;
        if is_refused_body(&statement, position) {
            return Err(self.error("declaration is not allowed in statement position"));
        }
        // Annex B.3.4 admits a plain function as an `if` clause in sloppy code only (ECMA-262 14.6.1).
        if self.strict
            && position == BodyPosition::IfClause
            && matches!(statement, Statement::Function { .. })
        {
            return Err(
                self.error("function declaration is not allowed as an if clause in strict code")
            );
        }
        // Annex B.3.2 allows a labelled plain function in sloppy code only (ECMA-262 14.13.1).
        if self.strict
            && position == BodyPosition::LabelBody
            && matches!(statement, Statement::Function { .. })
        {
            return Err(self.error("labelled function declaration is not allowed in strict code"));
        }
        Ok(statement)
    }

    fn statement(&mut self) -> Result<Statement, JsError> {
        if self.take(&TokenKind::Semicolon) {
            return Ok(Statement::Block(Vec::new()));
        }
        if self.take(&TokenKind::LeftBrace) {
            let statements = self.statement_list(true)?;
            self.require(&TokenKind::RightBrace, "expected '}' after block")?;
            validate_declaration_conflicts(&statements, false, self.strict)?;
            return Ok(Statement::Block(statements));
        }
        if self.at_contextual("debugger") && !self.current().escaped {
            // DebuggerStatement has an empty completion when no active
            // debugger is attached (ECMA-262 14.16). Keep normal ASI rules.
            self.advance();
            self.end_statement()?;
            return Ok(Statement::Block(Vec::new()));
        }
        let start = self.current().offset;
        if self.take(&TokenKind::Function) {
            let is_generator = self.take(&TokenKind::Star);
            return self.function_declaration(FunctionKind::new(false, is_generator), start);
        }
        // Module declarations are intentionally lowered into the shared page
        // realm. Static imports/exports are dependency metadata for the
        // browser loader, so consume their declaration here; the surrounding
        // module remains executable without aborting on syntax it cannot bind.
        if self.at_import_or_export_keyword() {
            // Import and export declarations are module-only (ECMA-262 16.2.1.1, 16.2.3.1).
            // A module's top-level items are parsed by `statement_list`, so one that
            // reaches this point is nested in a statement, or sits in a script.
            if self.module.is_some() {
                return Err(self.error(
                    "import and export declarations may only appear at the top level of a module",
                ));
            }
            return Err(self.error("import and export declarations are only allowed in a module"));
        }
        if matches!(&self.current().kind, TokenKind::Identifier(name) if name == "class") {
            let start = self.current().offset;
            self.advance();
            let TokenKind::Identifier(name) = self.current().kind.clone() else {
                return Err(self.error("class declaration requires a name"));
            };
            let name = name.into_owned();
            self.check_class_name(&name)?;
            self.advance();
            let (super_class, elements) = self.class_tail()?;
            return Ok(Statement::Class {
                offset: self.previous_offset(),
                name,
                super_class,
                elements,
                source: self.source_span(start),
            });
        }
        // An escaped `async` is an identifier, never the modifier (ECMA-262 12.7.2).
        if matches!(
            &self.current().kind,
            TokenKind::Identifier(name) if name == "async"
        ) && !self.current().escaped
            && matches!(
                self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                Some(TokenKind::Function)
            )
        {
            let start = self.current().offset;
            self.advance();
            self.advance();
            let is_generator = self.take(&TokenKind::Star);
            return self.function_declaration(FunctionKind::new(true, is_generator), start);
        }
        if self.take(&TokenKind::If) {
            return self.if_statement();
        }
        if self.take(&TokenKind::Switch) {
            return self.switch_statement();
        }
        if self.take(&TokenKind::While) {
            return self.while_statement();
        }
        if self.take(&TokenKind::Do) {
            return self.do_while_statement();
        }
        if self.take(&TokenKind::For) {
            return self.for_statement();
        }
        // `with` is a reserved word (ECMA-262 13.1.1), so at statement start
        // it always begins a `with` statement. An escaped spelling never acts
        // as a keyword, and then the reserved-name check refuses it instead.
        if self.at_contextual("with") && !self.current().escaped {
            self.advance();
            return self.with_statement();
        }
        if matches!(&self.current().kind, TokenKind::Identifier(_))
            && matches!(
                self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                Some(TokenKind::Colon)
            )
        {
            // The label is a loop label when the statement it names, past any
            // further labels, is an iteration statement (ECMA-262 14.7.1).
            let targets_loop = self.label_targets_loop();
            let TokenKind::Identifier(label) = self.advance().kind else {
                unreachable!("checked above");
            };
            let label = label.into_owned();
            self.check_contextual_binding(&label)?;
            // A label is a LabelIdentifier, so the strict reserved words are refused in strict code (ECMA-262 13.1.1).
            if self.strict && is_strict_reserved_word(&label) {
                return Err(self.error("reserved word cannot be a label in strict code"));
            }
            if self.labels.iter().any(|(active, _)| *active == label) {
                return Err(self.error("duplicate label in the label set"));
            }
            self.advance();
            self.labels.push((label.clone(), targets_loop));
            let body = self.statement_in(BodyPosition::LabelBody);
            self.labels.pop();
            let body = body?;
            return Ok(Statement::Labeled {
                offset: self.previous_offset(),
                label,
                body: Box::new(body),
            });
        }
        if self.take(&TokenKind::Break) {
            let label = self.take_loop_label();
            match &label {
                Some(name) if !self.labels.iter().any(|(active, _)| active == name) => {
                    return Err(self.error("break targets a label that does not enclose it"));
                }
                None if self.loop_depth == 0 && self.switch_depth == 0 => {
                    return Err(self.error("break is only valid inside a loop or switch"));
                }
                _ => {}
            }
            self.end_statement()?;
            return Ok(Statement::Break(label));
        }
        if self.take(&TokenKind::Continue) {
            let label = self.take_loop_label();
            match &label {
                Some(name)
                    if !self
                        .labels
                        .iter()
                        .any(|(active, is_loop)| active == name && *is_loop) =>
                {
                    return Err(self.error("continue targets a label that is not a loop"));
                }
                None if self.loop_depth == 0 => {
                    return Err(self.error("continue is only valid inside a loop"));
                }
                _ => {}
            }
            self.end_statement()?;
            return Ok(Statement::Continue(label));
        }
        if self.take(&TokenKind::Try) {
            return self.try_statement();
        }
        if self.take(&TokenKind::Throw) {
            // `throw [no LineTerminator here] Expression` (ECMA-262 14.14.1): a line break
            // after `throw` ends the statement, which then has no expression.
            if self.at(&TokenKind::Semicolon)
                || self.at(&TokenKind::RightBrace)
                || self.current().after_newline
            {
                return Err(self.error("throw requires an expression on the same line"));
            }
            let value = self.expression()?;
            self.end_statement()?;
            return Ok(Statement::Throw(value));
        }
        if self.take(&TokenKind::Return) {
            if self.function_depth == 0 {
                return Err(self.error("return is only valid inside a function"));
            }
            let value = if self.at(&TokenKind::Semicolon)
                || self.at(&TokenKind::RightBrace)
                || self.current().after_newline
            {
                None
            } else {
                Some(self.expression()?)
            };
            self.end_statement()?;
            return Ok(Statement::Return(value));
        }
        if let Some((kind, width)) = self.using_declaration_start(false) {
            self.advance_by(width);
            return self.variable_declaration(kind);
        }
        if !self.at_let_expression()
            && let Some(kind) = self.take_variable_kind()
        {
            return self.variable_declaration(kind);
        }
        let expression = self.expression()?;
        self.end_statement()?;
        Ok(Statement::Expression(expression))
    }

    /// Whether the `let` at the cursor is the identifier `let` starting an
    /// expression statement, as in `let = 1`. A `let` declaration is followed by
    /// a binding name or a destructuring pattern, and a name is a binding even
    /// when it is `let` itself, which is then an early error (ECMA-262 14.3.1,
    /// 13.3.1.1).
    fn at_let_expression(&self) -> bool {
        self.at(&TokenKind::Let)
            && !matches!(
                self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                Some(
                    TokenKind::Identifier(_)
                        | TokenKind::Let
                        | TokenKind::LeftBracket
                        | TokenKind::LeftBrace
                )
            )
    }

    /// The `using` or `await using` that begins a declaration at the cursor, and
    /// how many tokens it spans (ECMA-262 14.3.1, 14.3.3). `using` is a
    /// declaration only when a binding identifier follows on the same line, so
    /// `using` then a line break, or `using[x]`, stays an expression. In a `for`
    /// head `using of` is the identifier `using` unless `of` is followed by `=`,
    /// `;` or `,` (ECMA-262 14.7.5.1, `for (using of of …)`).
    fn using_declaration_start(&self, for_head: bool) -> Option<(VariableKind, usize)> {
        let first = self.tokens.get(self.cursor)?;
        let TokenKind::Identifier(word) = &first.kind else {
            return None;
        };
        if first.escaped {
            return None;
        }
        if word == "using" {
            let binding = self.tokens.get(self.cursor + 1)?;
            let TokenKind::Identifier(name) = &binding.kind else {
                return None;
            };
            if for_head && name == "of" && !self.for_head_of_declares_binding(self.cursor + 2) {
                return None;
            }
            return (!binding.after_newline).then_some((VariableKind::Using, 1));
        }
        if word == "await" && self.in_async {
            let using = self.tokens.get(self.cursor + 1)?;
            let binding = self.tokens.get(self.cursor + 2)?;
            let is_using = matches!(&using.kind, TokenKind::Identifier(name) if name == "using")
                && !using.escaped
                && !using.after_newline;
            let is_binding =
                matches!(binding.kind, TokenKind::Identifier(_)) && !binding.after_newline;
            return (is_using && is_binding).then_some((VariableKind::AwaitUsing, 2));
        }
        None
    }

    /// Whether the token at `index`, the one after `using of`, shows that `of` is
    /// a declared binding name rather than the `of` keyword.
    fn for_head_of_declares_binding(&self, index: usize) -> bool {
        matches!(
            self.tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Equal | TokenKind::Semicolon | TokenKind::Comma)
        )
    }

    /// Consume `count` tokens.
    fn advance_by(&mut self, count: usize) {
        for _ in 0..count {
            self.advance();
        }
    }

    /// One `import` or `export` declaration of a module (ECMA-262 §16.2).
    fn module_declaration(&mut self) -> Result<Statement, JsError> {
        let is_import =
            matches!(&self.advance().kind, TokenKind::Identifier(name) if name == "import");
        if is_import {
            self.import_declaration()?;
            Ok(Statement::Block(Vec::new()))
        } else {
            self.export_declaration()
        }
    }

    fn module_info(&mut self) -> &mut ModuleInfo {
        self.module.as_mut().expect("module mode checked by caller")
    }

    /// Whether the cursor is the contextual keyword `word`. A spelling with a
    /// Unicode escape is an identifier, never the keyword (ECMA-262 12.7.2).
    fn at_contextual(&self, word: &str) -> bool {
        matches!(&self.current().kind, TokenKind::Identifier(name) if name == word)
            && !self.current().escaped
    }

    /// A module specifier, recorded as an ordinary request.
    fn module_specifier(&mut self) -> Result<ModuleRequest, JsError> {
        let specifier = self.module_specifier_unrecorded()?;
        self.module_info()
            .add_request(&specifier, ImportPhase::Evaluation);
        Ok(specifier)
    }

    /// A module specifier that the caller records with its own phase.
    fn module_specifier_unrecorded(&mut self) -> Result<ModuleRequest, JsError> {
        let TokenKind::String(specifier) = self.current().kind.clone() else {
            return Err(self.error("expected a module specifier string"));
        };
        self.advance();
        // Preserve attributes for HostLoadImportedModule and module-request
        // identity, including re-exports.
        let attributes = if (self.at_contextual("with") || self.at_contextual("assert"))
            && matches!(
                self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                Some(TokenKind::LeftBrace)
            ) {
            self.advance();
            self.import_attributes()?
        } else {
            Vec::new()
        };
        Ok(ModuleRequest::new(specifier.to_lossy(), attributes))
    }

    /// An `IdentifierName` or string literal in import/export-name position. A
    /// string name must be well-formed Unicode (ECMA-262 16.2.3.1).
    fn module_export_name(&mut self) -> Result<String, JsError> {
        match self.current().kind.clone() {
            TokenKind::String(name) => {
                if !name.is_well_formed() {
                    return Err(self.error("module export name is not well-formed Unicode"));
                }
                self.advance();
                Ok(name.to_key())
            }
            TokenKind::Number(_) | TokenKind::BigInt(_) => {
                Err(self.error("expected an import or export name"))
            }
            // Any reserved word is an IdentifierName here, so `as import` is valid.
            _ => self.property_name(),
        }
    }

    fn expect_from(&mut self) -> Result<ModuleRequest, JsError> {
        if !self.at_contextual("from") {
            return Err(self.error("expected 'from' in module declaration"));
        }
        self.advance();
        self.module_specifier()
    }

    /// `from` and a specifier that the import declaration records with its phase.
    fn expect_from_unrecorded(&mut self) -> Result<ModuleRequest, JsError> {
        if !self.at_contextual("from") {
            return Err(self.error("expected 'from' in module declaration"));
        }
        self.advance();
        self.module_specifier_unrecorded()
    }

    /// The token kind `offset` places after the cursor.
    fn peek_kind(&self, offset: usize) -> Option<&TokenKind<'src>> {
        self.tokens
            .get(self.cursor + offset)
            .map(|token| &token.kind)
    }

    /// The phase of the import declaration at the cursor, consuming its keyword.
    /// `import defer * as ns from` is a deferred namespace import, and `import source
    /// x from` a source-phase one. Anything else, including `import defer from`
    /// with a binding named `defer`, is an ordinary import.
    fn import_phase(&mut self) -> ImportPhase {
        if self.at_contextual("defer") && matches!(self.peek_kind(1), Some(TokenKind::Star)) {
            self.advance();
            return ImportPhase::Defer;
        }
        if self.at_contextual("source")
            && matches!(self.peek_kind(1), Some(TokenKind::Identifier(_)))
            && matches!(self.peek_kind(2), Some(TokenKind::Identifier(word)) if word == "from")
            && matches!(self.peek_kind(3), Some(TokenKind::String(_)))
        {
            self.advance();
            return ImportPhase::Source;
        }
        ImportPhase::Evaluation
    }

    /// `await` cannot name a binding or label in async code and `yield` cannot
    /// in generator code (ECMA-262 13.1.1, 14.1.1, 14.4.1). A module's top level
    /// counts as async, so `await` is reserved there too.
    fn check_contextual_binding(&self, name: &str) -> Result<(), JsError> {
        if ALWAYS_RESERVED_NAMES.contains(&name) {
            return Err(self.error("reserved word cannot be used as a binding name"));
        }
        if self.in_async && name == "await" {
            return Err(self.error("await cannot be a binding name in async code"));
        }
        if self.module.is_some() && name == "await" {
            return Err(self.error("await cannot be a binding name in module code"));
        }
        if self.strict && is_strict_reserved_word(name) {
            return Err(self.error("strict reserved word cannot be a binding name"));
        }
        if self.in_generator && name == "yield" {
            return Err(self.error("yield cannot be a binding name in generator code"));
        }
        if self.static_block_await && name == "await" {
            return Err(self.error("await cannot be a binding name in a class static block"));
        }
        Ok(())
    }

    fn local_identifier(&mut self) -> Result<String, JsError> {
        let TokenKind::Identifier(name) = self.current().kind.clone() else {
            return Err(self.error("expected a binding identifier"));
        };
        self.advance();
        Ok(name.into_owned())
    }

    fn import_declaration(&mut self) -> Result<(), JsError> {
        if matches!(self.current().kind, TokenKind::String(_)) {
            self.module_specifier()?;
            self.end_statement()?;
            return Ok(());
        }
        let phase = self.import_phase();
        // (imported, local) pairs, resolved against the specifier afterwards.
        let mut entries: Vec<(ImportName, String)> = Vec::new();
        if matches!(&self.current().kind, TokenKind::Identifier(_)) {
            let local = self.local_identifier()?;
            entries.push((ImportName::Named("default".to_owned()), local));
            if !self.take(&TokenKind::Comma) {
                let request = self.expect_from_unrecorded()?;
                self.finish_import(&request, phase, entries)?;
                return Ok(());
            }
        }
        if self.take(&TokenKind::Star) {
            if !self.at_contextual("as") {
                return Err(self.error("expected 'as' after '*' in import"));
            }
            self.advance();
            let local = self.local_identifier()?;
            entries.push((ImportName::Namespace, local));
        } else if self.take(&TokenKind::LeftBrace) {
            while !self.at(&TokenKind::RightBrace) {
                let imported = self.module_export_name()?;
                let local = if self.at_contextual("as") {
                    self.advance();
                    self.local_identifier()?
                } else {
                    imported.clone()
                };
                entries.push((ImportName::Named(imported), local));
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.require(&TokenKind::RightBrace, "expected '}' in import list")?;
        } else {
            return Err(self.error("malformed import declaration"));
        }
        let request = self.expect_from_unrecorded()?;
        self.finish_import(&request, phase, entries)?;
        Ok(())
    }

    fn finish_import(
        &mut self,
        request: &ModuleRequest,
        phase: ImportPhase,
        entries: Vec<(ImportName, String)>,
    ) -> Result<(), JsError> {
        self.end_statement()?;
        self.module_info().add_request(request, phase);
        for (imported, local) in entries {
            self.module_info().imports.push(ImportEntry {
                request: request.key(),
                imported,
                local,
                phase,
            });
        }
        Ok(())
    }

    fn export_declaration(&mut self) -> Result<Statement, JsError> {
        if self.take(&TokenKind::Star) {
            let exported = if self.at_contextual("as") {
                self.advance();
                Some(self.module_export_name()?)
            } else {
                None
            };
            let request = self.expect_from()?;
            self.end_statement()?;
            match exported {
                Some(exported) => self.module_info().indirect_exports.push(IndirectExport {
                    exported,
                    request: request.key(),
                    imported: ImportName::Namespace,
                }),
                None => self.module_info().star_exports.push(request.key()),
            }
            return Ok(Statement::Block(Vec::new()));
        }
        if self.take(&TokenKind::LeftBrace) {
            let mut names = Vec::new();
            // A string name is a valid local name only with a `from` clause (ECMA-262 16.2.3.1).
            let mut string_local = false;
            while !self.at(&TokenKind::RightBrace) {
                string_local |= matches!(self.current().kind, TokenKind::String(_));
                let local = self.module_export_name()?;
                let exported = if self.at_contextual("as") {
                    self.advance();
                    self.module_export_name()?
                } else {
                    local.clone()
                };
                names.push((local, exported));
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.require(&TokenKind::RightBrace, "expected '}' in export list")?;
            if self.at_contextual("from") {
                self.advance();
                let request = self.module_specifier()?;
                for (imported, exported) in names {
                    self.module_info().indirect_exports.push(IndirectExport {
                        exported,
                        request: request.key(),
                        imported: ImportName::Named(imported),
                    });
                }
            } else {
                if string_local {
                    return Err(self.error("a string export name needs a from clause"));
                }
                for (local, exported) in names {
                    self.module_info().local_exports.push((exported, local));
                }
            }
            self.end_statement()?;
            return Ok(Statement::Block(Vec::new()));
        }
        if self.take(&TokenKind::Default) {
            return self.export_default();
        }
        // `export var|let|const|function|class|async function`: the wrapped
        // declaration stays in the body and its bound names become exports.
        // `using` is not an exportable declaration (ECMA-262 16.2.3).
        if self.using_declaration_start(false).is_some() {
            return Err(self.error("using declarations cannot be exported"));
        }
        let declaration = self.statement()?;
        let mut names = Vec::new();
        match &declaration {
            Statement::Variable { name, .. }
            | Statement::Function { name, .. }
            | Statement::Class { name, .. } => names.push(name.clone()),
            Statement::VariableList { declarations, .. } => {
                for (target, _) in declarations {
                    names.extend(target.names());
                }
            }
            _ => return Err(self.error("unsupported export declaration")),
        }
        for name in names {
            self.module_info().local_exports.push((name.clone(), name));
        }
        Ok(declaration)
    }

    fn export_default(&mut self) -> Result<Statement, JsError> {
        let named_declaration = match &self.current().kind {
            TokenKind::Function => {
                matches!(
                    self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                    Some(TokenKind::Identifier(_))
                ) || matches!(
                    (
                        self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                        self.tokens.get(self.cursor + 2).map(|token| &token.kind),
                    ),
                    (Some(TokenKind::Star), Some(TokenKind::Identifier(_)))
                )
            }
            TokenKind::Identifier(word) if word == "class" => matches!(
                self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                Some(TokenKind::Identifier(name)) if name != "extends"
            ),
            TokenKind::Identifier(word) if word == "async" && !self.current().escaped => matches!(
                (
                    self.tokens.get(self.cursor + 1).map(|token| &token.kind),
                    self.tokens.get(self.cursor + 2).map(|token| &token.kind),
                    self.tokens.get(self.cursor + 3).map(|token| &token.kind),
                ),
                (Some(TokenKind::Function), Some(TokenKind::Identifier(_)), _)
                    | (
                        Some(TokenKind::Function),
                        Some(TokenKind::Star),
                        Some(TokenKind::Identifier(_))
                    )
            ),
            _ => false,
        };
        if named_declaration {
            let declaration = self.statement()?;
            let (Statement::Function { name, .. } | Statement::Class { name, .. }) = &declaration
            else {
                return Err(self.error("unsupported default export declaration"));
            };
            let local = name.clone();
            self.module_info()
                .local_exports
                .push(("default".to_owned(), local));
            return Ok(declaration);
        }
        // An anonymous `function` or `async function` is a declaration, not an
        // expression, so no operator or call can follow it on its statement
        // (ECMA-262 16.2.3.1): `export default function () {}()` is refused.
        let is_async = self.at_contextual("async")
            && self.tokens.get(self.cursor + 1).is_some_and(|next| {
                matches!(next.kind, TokenKind::Function) && !next.after_newline
            });
        if is_async || self.at(&TokenKind::Function) {
            let start = self.current().offset;
            if is_async {
                self.advance();
            }
            self.advance();
            // An anonymous default function is a hoisted declaration (ECMA-262
            // 16.2.3.7), so importers can call it before the module body runs.
            let Expr::Function {
                parameters,
                body,
                offset,
                kind,
                strict,
                source,
                ..
            } = self.function_expression(is_async, start)?
            else {
                return Err(self.error("expected an anonymous default function"));
            };
            self.module_info()
                .local_exports
                .push(("default".to_owned(), DEFAULT_BINDING.to_owned()));
            return Ok(Statement::Function {
                name: DEFAULT_BINDING.to_owned(),
                parameters: parameters.into_vec(),
                body,
                offset,
                kind,
                strict,
                annex_b_var: false,
                source: *source,
            });
        }
        // Anonymous class declarations and every other expression are evaluated in
        // place and bound to the hidden default binding.
        let value = self.assignment()?;
        self.end_statement()?;
        self.module_info()
            .local_exports
            .push(("default".to_owned(), DEFAULT_BINDING.to_owned()));
        Ok(Statement::Variable {
            kind: VariableKind::Const,
            name: DEFAULT_BINDING.to_owned(),
            value: Some(value),
            offset: self.previous_offset(),
        })
    }

    /// The `{ key: "value", ... }` of import attributes (ECMA-262 16.2.2.1). A key is
    /// an `IdentifierName` or a string, a value is a string literal, and a key may
    /// appear once: a repeated key is an early error.
    fn import_attributes(&mut self) -> Result<Vec<(String, String)>, JsError> {
        self.require(
            &TokenKind::LeftBrace,
            "expected '{' after import attributes",
        )?;
        let mut attributes: Vec<(String, String)> = Vec::new();
        while !self.at(&TokenKind::RightBrace) {
            let key = match self.current().kind.clone() {
                TokenKind::String(key) => {
                    self.advance();
                    key.to_key()
                }
                TokenKind::Number(_) | TokenKind::BigInt(_) => {
                    return Err(self.error("expected an import attribute key"));
                }
                _ => self.property_name()?,
            };
            self.require(
                &TokenKind::Colon,
                "expected ':' after an import attribute key",
            )?;
            let TokenKind::String(value) = self.current().kind.clone() else {
                return Err(self.error("an import attribute value must be a string literal"));
            };
            self.advance();
            if attributes.iter().any(|(existing, _)| existing == &key) {
                return Err(self.error("duplicate import attribute key"));
            }
            attributes.push((key, value.to_key()));
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.require(
            &TokenKind::RightBrace,
            "expected '}' after import attributes",
        )?;
        Ok(attributes)
    }

    /// Consume an identifier in `break`/`continue` label position. A line
    /// terminator ends the statement instead of introducing a label.
    /// Whether the labelled statement at the cursor (`label :`) names an
    /// iteration statement, looking past any further labels (ECMA-262 14.7.1).
    fn label_targets_loop(&self) -> bool {
        let mut index = self.cursor + 2;
        loop {
            let next = self.tokens.get(index + 1).map(|token| &token.kind);
            match self.tokens.get(index).map(|token| &token.kind) {
                Some(TokenKind::Identifier(_)) if matches!(next, Some(TokenKind::Colon)) => {
                    index += 2;
                }
                Some(kind) => {
                    return matches!(kind, TokenKind::For | TokenKind::While | TokenKind::Do);
                }
                None => return false,
            }
        }
    }

    fn take_loop_label(&mut self) -> Option<String> {
        if let TokenKind::Identifier(name) = &self.current().kind {
            if self.current().after_newline {
                return None;
            }
            let name = name.to_string();
            self.advance();
            Some(name)
        } else {
            None
        }
    }

    /// Comma-separated expression sequence (the comma operator).
    fn expression(&mut self) -> Result<Expr, JsError> {
        let first = self.assignment()?;
        if !self.take(&TokenKind::Comma) {
            return Ok(first);
        }
        let mut expressions = vec![first, self.assignment()?];
        while self.take(&TokenKind::Comma) {
            expressions.push(self.assignment()?);
        }
        Ok(Expr::Sequence(expressions))
    }

    fn take_variable_kind(&mut self) -> Option<VariableKind> {
        if self.take(&TokenKind::Let) {
            Some(VariableKind::Let)
        } else if self.take(&TokenKind::Const) {
            Some(VariableKind::Const)
        } else if self.take(&TokenKind::Var) {
            Some(VariableKind::Var)
        } else {
            None
        }
    }

    /// The declaration keyword at the start of a `for` head, consumed: a
    /// `let`/`const`/`var`, or a `using`/`await using` declaration.
    fn take_for_head_declaration_kind(&mut self) -> Option<VariableKind> {
        if let Some((kind, width)) = self.using_declaration_start(true) {
            self.advance_by(width);
            return Some(kind);
        }
        // A sloppy `let` can be an identifier in a three-part or for-in
        // head, e.g. `for (let = 0; ...)` or `for (let in obj)`.
        if self.at_let_expression() {
            return None;
        }
        self.take_variable_kind()
    }

    fn declaration_binding(&mut self, kind: VariableKind) -> Result<BindingPattern, JsError> {
        if self.at(&TokenKind::LeftBrace) || self.at(&TokenKind::LeftBracket) {
            if kind.is_disposable() {
                return Err(self.error("using declarations cannot destructure"));
            }
            return self.in_allowed(Self::binding_pattern);
        }
        let name = match self.advance().kind {
            TokenKind::Identifier(name) => name.into_owned(),
            // `var let` is a sloppy-mode binding (ECMA-262 14.3.2.1).
            TokenKind::Let if kind == VariableKind::Var && !self.strict => "let".to_owned(),
            _ => return Err(self.error("expected a binding after declaration keyword")),
        };
        self.check_contextual_binding(&name)?;
        Ok(BindingPattern::Identifier(name))
    }

    fn variable_declaration(&mut self, kind: VariableKind) -> Result<Statement, JsError> {
        let first = self.declaration_binding(kind)?;
        let statement = self.declaration_after_binding(kind, first)?;
        self.end_statement()?;
        Ok(statement)
    }

    /// A `for` head only reveals whether it is a declaration list or a
    /// for-in/of binding after parsing the first name or pattern. Continue
    /// from that binding, keeping nested functions and their statements once.
    fn declaration_after_binding(
        &mut self,
        kind: VariableKind,
        binding: BindingPattern,
    ) -> Result<Statement, JsError> {
        self.declaration_after_binding_with_initializer(kind, binding, None)
    }

    fn declaration_after_binding_with_initializer(
        &mut self,
        kind: VariableKind,
        mut binding: BindingPattern,
        mut first_initializer: Option<Expr>,
    ) -> Result<Statement, JsError> {
        let mut declarations = Vec::new();
        loop {
            let value = if let Some(value) = first_initializer.take() {
                Some(value)
            } else if self.take(&TokenKind::Equal) {
                Some(self.assignment()?)
            } else if !matches!(binding, BindingPattern::Identifier(_)) {
                return Err(self.error("destructuring declarations require an initializer"));
            } else if kind.is_immutable() {
                return Err(self.error(if kind.is_disposable() {
                    "using declarations require an initializer"
                } else {
                    "const declarations require an initializer"
                }));
            } else {
                None
            };
            let more = self.take(&TokenKind::Comma);
            let target = match binding {
                // The usual single name needs no temporary declarations vector.
                BindingPattern::Identifier(name) if declarations.is_empty() && !more => {
                    return Ok(Statement::Variable {
                        offset: self.previous_offset(),
                        kind,
                        name,
                        value,
                    });
                }
                BindingPattern::Identifier(name) => BindingTarget::Name(name),
                pattern => BindingTarget::Pattern(pattern),
            };
            if declarations.is_empty() {
                declarations.reserve_exact(if more { 2 } else { 1 });
            }
            declarations.push((target, value));
            if !more {
                break;
            }
            binding = self.declaration_binding(kind)?;
        }
        Ok(Statement::VariableList {
            offset: self.previous_offset(),
            kind,
            declarations,
        })
    }

    fn binding_pattern(&mut self) -> Result<BindingPattern, JsError> {
        if self.take(&TokenKind::LeftBrace) {
            let mut properties = Vec::new();
            let mut rest = None;
            while !self.at(&TokenKind::RightBrace) && !self.at(&TokenKind::Eof) {
                if self.take(&TokenKind::Ellipsis) {
                    // A BindingRestProperty requires a BindingIdentifier.
                    let TokenKind::Identifier(name) = self.advance().kind else {
                        return Err(self.error("expected a name after object rest"));
                    };
                    self.check_contextual_binding(&name)?;
                    rest = Some(Box::new(BindingPattern::Identifier(name.into_owned())));
                    break;
                }
                // `PropertyName : AssignmentElement`, so a computed key may
                // carry an arbitrary expression evaluated in binding order.
                // Only an identifier token may stand alone; a keyword or an
                // escaped reserved word spelling the same name may not.
                let shorthand_candidate = matches!(&self.current().kind, TokenKind::Identifier(_));
                let key = self.property_key()?;
                let mut pattern = if self.take(&TokenKind::Colon) {
                    self.binding_pattern()?
                } else if let PropertyKey::Static(property) = &key
                    && shorthand_candidate
                    && is_identifier_name(property.as_str())
                {
                    let property = property.as_str().to_owned();
                    self.check_contextual_binding(&property)?;
                    BindingPattern::Identifier(property)
                } else {
                    return Err(self.error("object binding shorthand requires an identifier"));
                };
                if self.take(&TokenKind::Equal) {
                    pattern = BindingPattern::Default {
                        pattern: Box::new(pattern),
                        value: Box::new(self.assignment()?),
                    };
                }
                properties.push((key, pattern));
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.require(
                &TokenKind::RightBrace,
                "expected '}' after object binding pattern",
            )?;
            return Ok(BindingPattern::Object { properties, rest });
        }
        if self.take(&TokenKind::LeftBracket) {
            let mut elements = Vec::new();
            let mut rest = None;
            while !self.at(&TokenKind::RightBracket) && !self.at(&TokenKind::Eof) {
                if self.take(&TokenKind::Comma) {
                    elements.push(None);
                    continue;
                }
                if self.take(&TokenKind::Ellipsis) {
                    rest = Some(Box::new(self.binding_pattern()?));
                    break;
                }
                let mut pattern = self.binding_pattern()?;
                if self.take(&TokenKind::Equal) {
                    pattern = BindingPattern::Default {
                        pattern: Box::new(pattern),
                        value: Box::new(self.assignment()?),
                    };
                }
                elements.push(Some(pattern));
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.require(
                &TokenKind::RightBracket,
                "expected ']' after array binding pattern",
            )?;
            return Ok(BindingPattern::Array { elements, rest });
        }
        let TokenKind::Identifier(name) = self.advance().kind else {
            return Err(self.error("expected a binding identifier or pattern"));
        };
        self.check_contextual_binding(&name)?;
        Ok(BindingPattern::Identifier(name.into_owned()))
    }

    /// Lower one pattern-bearing declarator into the list form, keeping a
    /// single pattern declarator on the compact `Variable` shape by way of a
    /// synthetic single-element list the caller unwraps.
    fn lower_declarator(
        pattern: BindingPattern,
        initializer: Expr,
        declarations: &mut Vec<(BindingTarget, Option<Expr>)>,
    ) {
        declarations.push((BindingTarget::Pattern(pattern), Some(initializer)));
    }

    fn function_declaration(
        &mut self,
        kind: FunctionKind,
        start: usize,
    ) -> Result<Statement, JsError> {
        let TokenKind::Identifier(name) = self.advance().kind else {
            return Err(self.error("expected a function name"));
        };
        let name = name.into_owned();
        // The name is bound in the enclosing code, so `await` and `yield` are
        // checked against that code's own context (ECMA-262 14.1.1, 15.2.1).
        self.check_contextual_binding(&name)?;
        let (parameters, body, strict) = self.function_tail(kind)?;
        // The name of a function whose code is strict is a restricted binding (ECMA-262 15.2.1).
        if strict && is_strict_restricted_binding(&name) {
            return Err(self.error("function name is not allowed in strict code"));
        }
        Ok(Statement::Function {
            offset: self.previous_offset(),
            name,
            parameters,
            body: body.into(),
            kind,
            strict,
            annex_b_var: false,
            source: self.source_span(start),
        })
    }

    fn if_statement(&mut self) -> Result<Statement, JsError> {
        self.require(&TokenKind::LeftParen, "expected '(' after if")?;
        let condition = self.expression()?;
        self.require(&TokenKind::RightParen, "expected ')' after if condition")?;
        let consequent = Box::new(self.if_clause()?);
        let alternate = if self.take(&TokenKind::Else) {
            Some(Box::new(self.if_clause()?))
        } else {
            None
        };
        Ok(Statement::If {
            offset: self.previous_offset(),
            condition,
            consequent,
            alternate,
        })
    }

    /// A clause of an `if` statement. Annex B.3.4 treats a plain function
    /// declaration there as the sole statement of a block, so it is one here.
    fn if_clause(&mut self) -> Result<Statement, JsError> {
        let statement = self.statement_in(BodyPosition::IfClause)?;
        Ok(match statement {
            Statement::Function { .. } => Statement::Block(vec![statement]),
            statement => statement,
        })
    }

    fn with_statement(&mut self) -> Result<Statement, JsError> {
        // Class bodies are strict code too (ECMA-262 11.2.2).
        if self.strict {
            return Err(self.error("with statement is not allowed in strict mode"));
        }
        self.require(&TokenKind::LeftParen, "expected '(' after with")?;
        let object = self.expression()?;
        self.require(&TokenKind::RightParen, "expected ')' after with object")?;
        let body = if self.at(&TokenKind::Let) {
            self.let_expression_body()?
        } else {
            let body = self.statement()?;
            if is_declaration(&body) {
                return Err(self.error("a declaration cannot be the body of a with statement"));
            }
            body
        };
        Ok(Statement::With {
            offset: self.previous_offset(),
            object,
            body: Box::new(body),
        })
    }

    /// A `with` body that starts with `let`. A lexical declaration is not a
    /// `Statement` (ECMA-262 14.11), so `let` is an identifier there and a line
    /// break ends the expression statement (ASI). `let [` can never begin an
    /// expression statement (ECMA-262 14.1.1), line break or not.
    fn let_expression_body(&mut self) -> Result<Statement, JsError> {
        let next = self.tokens.get(self.cursor + 1);
        if matches!(next.map(|token| &token.kind), Some(TokenKind::LeftBracket)) {
            return Err(self.error("let [ cannot begin a statement"));
        }
        let ends_statement = next.is_none_or(|token| {
            token.after_newline
                || matches!(
                    token.kind,
                    TokenKind::Semicolon | TokenKind::RightBrace | TokenKind::Eof
                )
        });
        if !ends_statement {
            return Err(self.error("a declaration cannot be the body of a with statement"));
        }
        self.advance();
        self.end_statement()?;
        Ok(Statement::Expression(Expr::Identifier("let".to_owned())))
    }

    /// Whether the directive prologue starting at token `index` contains
    /// `"use strict"` (ECMA-262 11.2.1). Each directive is a string literal
    /// that forms a whole expression statement.
    ///
    /// A directive before `"use strict"` that contains a legacy octal escape is
    /// an early error, because the strict code it precedes rejects it (ECMA-262
    /// B.1.2): the prologue is scanned before the body's directives are parsed.
    fn prologue_is_strict(&self, mut index: usize) -> Result<bool, JsError> {
        let mut legacy_directive = None;
        loop {
            let Some(Token {
                kind: TokenKind::String(text),
                legacy_syntax,
                offset,
                ..
            }) = self.tokens.get(index)
            else {
                return Ok(false);
            };
            if *legacy_syntax && legacy_directive.is_none() {
                legacy_directive = Some(*offset);
            }
            let next = index + 1;
            index = match self.tokens.get(next) {
                Some(Token {
                    kind: TokenKind::Semicolon,
                    ..
                }) => next + 1,
                Some(Token {
                    kind: TokenKind::RightBrace | TokenKind::Eof,
                    ..
                })
                | None => next,
                // A line break ends the directive only when the next token
                // cannot continue the expression (`"a"\n(b)` is a call).
                Some(token) if token.after_newline && !continues_expression(&token.kind) => next,
                Some(_) => return Ok(false),
            };
            if text == "use strict" {
                return match legacy_directive {
                    Some(offset) => Err(JsError::syntax(
                        "octal escape sequence in a directive before \"use strict\"",
                        offset,
                    )),
                    None => Ok(true),
                };
            }
        }
    }

    fn switch_statement(&mut self) -> Result<Statement, JsError> {
        self.require(&TokenKind::LeftParen, "expected '(' after switch")?;
        let expression = self.expression()?;
        self.require(
            &TokenKind::RightParen,
            "expected ')' after switch expression",
        )?;
        self.require(
            &TokenKind::LeftBrace,
            "expected '{' after switch expression",
        )?;
        let mut cases = Vec::new();
        let mut has_default = false;
        self.switch_depth = self.switch_depth.saturating_add(1);
        while !self.at(&TokenKind::RightBrace) && !self.at(&TokenKind::Eof) {
            let tests = if self.take(&TokenKind::Case) {
                // A case label is a full Expression, so comma-separated
                // alternatives such as `case a, b:` are legal.
                let mut tests = vec![self.assignment()?];
                while self.take(&TokenKind::Comma) {
                    tests.push(self.assignment()?);
                }
                self.require(&TokenKind::Colon, "expected ':' after case expression")?;
                tests
            } else if self.take(&TokenKind::Default) {
                // A CaseBlock has at most one DefaultClause (ECMA-262 14.12.1).
                if has_default {
                    return Err(self.error("a switch statement may have only one default clause"));
                }
                has_default = true;
                self.require(&TokenKind::Colon, "expected ':' after default")?;
                Vec::new()
            } else {
                return Err(self.error("expected case or default in switch"));
            };
            let mut consequent = Vec::new();
            while !self.at(&TokenKind::Case)
                && !self.at(&TokenKind::Default)
                && !self.at(&TokenKind::RightBrace)
                && !self.at(&TokenKind::Eof)
            {
                self.reserve_statement()?;
                // A clause's statements have no block scope to dispose a `using` in (ECMA-262 14.12.1).
                if self.using_declaration_start(false).is_some() {
                    return Err(self.error("using declaration is not allowed in a case clause"));
                }
                consequent.push(self.statement()?);
            }
            cases.push((tests, consequent));
        }
        self.switch_depth = self.switch_depth.saturating_sub(1);
        self.require(&TokenKind::RightBrace, "expected '}' after switch")?;
        validate_declaration_conflicts(
            cases.iter().flat_map(|(_, body)| body),
            false,
            self.strict,
        )?;
        Ok(Statement::Switch {
            offset: self.previous_offset(),
            expression,
            cases,
        })
    }

    fn while_statement(&mut self) -> Result<Statement, JsError> {
        self.require(&TokenKind::LeftParen, "expected '(' after while")?;
        let condition = self.expression()?;
        self.require(&TokenKind::RightParen, "expected ')' after while condition")?;
        self.loop_depth = self.loop_depth.saturating_add(1);
        let body = self.statement_in(BodyPosition::LoopBody);
        self.loop_depth = self.loop_depth.saturating_sub(1);
        Ok(Statement::While {
            offset: self.previous_offset(),
            condition,
            body: Box::new(body?),
        })
    }

    fn do_while_statement(&mut self) -> Result<Statement, JsError> {
        self.loop_depth = self.loop_depth.saturating_add(1);
        let body = self.statement_in(BodyPosition::LoopBody);
        self.loop_depth = self.loop_depth.saturating_sub(1);
        let body = body?;
        self.require(&TokenKind::While, "expected 'while' after do body")?;
        self.require(&TokenKind::LeftParen, "expected '(' after while")?;
        let condition = self.expression()?;
        self.require(&TokenKind::RightParen, "expected ')' after while condition")?;
        let _ = self.take(&TokenKind::Semicolon);
        Ok(Statement::DoWhile {
            offset: self.previous_offset(),
            condition: Box::new(condition),
            body: Box::new(body),
        })
    }

    fn for_statement(&mut self) -> Result<Statement, JsError> {
        // `for await` is only a loop head inside an async body (ECMA-262 §14.7.5).
        let is_await = self.in_async
            && matches!(&self.current().kind, TokenKind::Identifier(name) if name == "await");
        if is_await {
            self.advance();
        }
        let statement = self.for_statement_head(is_await)?;
        if is_await && !matches!(statement, Statement::ForOf { .. }) {
            return Err(self.error("expected 'of' after for await"));
        }
        Ok(statement)
    }

    fn for_statement_head(&mut self, is_await: bool) -> Result<Statement, JsError> {
        self.require(&TokenKind::LeftParen, "expected '(' after for")?;
        self.no_in = true;
        let initializer = if self.take(&TokenKind::Semicolon) {
            None
        } else if let Some(kind) = self.take_for_head_declaration_kind() {
            let declaration_start = self.cursor;
            let pattern = self.declaration_binding(kind)?;
            // Annex B.3.5: only a simple var declaration in nonstrict for-in
            // may have an initializer. Parse it once so ordinary for heads
            // preserve the same expression and its observable evaluation.
            let legacy_initializer = if !self.strict
                && kind == VariableKind::Var
                && matches!(pattern, BindingPattern::Identifier(_))
                && self.take(&TokenKind::Equal)
            {
                Some(self.assignment()?)
            } else {
                None
            };
            if self.take(&TokenKind::In) {
                // `for (using x in …)` has no `for-in` form (ECMA-262 14.7.5.1).
                if kind.is_disposable() {
                    return Err(self.error("using declarations are not allowed in for-in"));
                }
                self.no_in = false;
                let iterable = self.expression()?;
                let iterable = match (&pattern, legacy_initializer) {
                    (BindingPattern::Identifier(name), Some(value)) => {
                        let initializer = Expr::Assignment {
                            offset: self.previous_offset(),
                            target: Box::new(Expr::Identifier(name.clone())),
                            value: Box::new(value),
                            parenthesized_target: false,
                        };
                        Expr::Sequence(vec![initializer, iterable])
                    }
                    _ => iterable,
                };
                self.require(&TokenKind::RightParen, "expected ')' after for-in clauses")?;
                self.loop_depth = self.loop_depth.saturating_add(1);
                let body = self.statement_in(BodyPosition::LoopBody);
                self.loop_depth = self.loop_depth.saturating_sub(1);
                let offset = self.previous_offset();
                let body = body?;
                let mut head_tdz = Vec::new();
                if kind != VariableKind::Var {
                    collect_binding_names(&pattern, &mut head_tdz);
                    validate_head_against_body(&head_tdz, &body)?;
                }
                return Ok(match pattern {
                    BindingPattern::Identifier(name) => Statement::ForIn {
                        offset,
                        kind,
                        name,
                        head_tdz,
                        head_assignment: None,
                        iterable,
                        body: Box::new(body),
                    },
                    pattern => {
                        // A destructuring declaration binds its names from one
                        // temporary at the top of each iteration, as the for-of
                        // form does, so the names get the declared kind per iteration.
                        let temporary = format!("\0for_in_{}", declaration_start);
                        let mut declarations = Vec::new();
                        Self::lower_declarator(
                            pattern,
                            Expr::Identifier(temporary.clone()),
                            &mut declarations,
                        );
                        let declared = Statement::VariableList {
                            offset,
                            kind,
                            declarations,
                        };
                        // The head's BoundNames must not repeat a lexical name (ECMA-262 14.7.5.1).
                        validate_declaration_conflicts(
                            std::slice::from_ref(&declared),
                            false,
                            self.strict,
                        )?;
                        let body = Statement::Block(vec![declared, body]);
                        Statement::ForIn {
                            offset,
                            kind: VariableKind::Var,
                            name: temporary,
                            head_tdz,
                            head_assignment: None,
                            iterable,
                            body: Box::new(body),
                        }
                    }
                });
            }
            // An escaped `of` is not the contextual keyword (ECMA-262 12.7.2).
            if self.at_contextual("of") && !self.current().escaped {
                if legacy_initializer.is_some() {
                    return Err(self.error("for-of declarations cannot have initializers"));
                }
                self.advance();
                self.no_in = false;
                // `for (… of …)` takes an AssignmentExpression, so a comma is not
                // allowed here (ECMA-262 14.7.5.1).
                let iterable = self.assignment()?;
                self.require(&TokenKind::RightParen, "expected ')' after for-of clauses")?;
                self.loop_depth = self.loop_depth.saturating_add(1);
                let body = self.statement_in(BodyPosition::LoopBody);
                self.loop_depth = self.loop_depth.saturating_sub(1);
                let body = body?;
                let mut head_tdz = Vec::new();
                if kind != VariableKind::Var {
                    collect_binding_names(&pattern, &mut head_tdz);
                    validate_head_against_body(&head_tdz, &body)?;
                }
                let name = match pattern {
                    BindingPattern::Identifier(name) => name,
                    pattern => {
                        // The loop variable is one temporary, and the pattern is
                        // destructured from it at the top of the body. The
                        // temporary is a `var` so it is shared across
                        // iterations; the pattern's own names keep the declared
                        // kind, which is what gives `for (const [k] of ..)` its
                        // per-iteration binding.
                        let temporary = format!("\0for_of_{}", declaration_start);
                        let mut declarations = Vec::new();
                        Self::lower_declarator(
                            pattern,
                            Expr::Identifier(temporary.clone()),
                            &mut declarations,
                        );
                        let declared = Statement::VariableList {
                            offset: self.previous_offset(),
                            kind,
                            declarations,
                        };
                        // The head's BoundNames must not repeat a lexical name (ECMA-262 14.7.5.1).
                        validate_declaration_conflicts(
                            std::slice::from_ref(&declared),
                            false,
                            self.strict,
                        )?;
                        let body = Statement::Block(vec![declared, body]);
                        return Ok(Statement::ForOf {
                            offset: self.previous_offset(),
                            kind: VariableKind::Var,
                            name: temporary,
                            head_tdz,
                            head_assignment: None,
                            iterable,
                            body: Box::new(body),
                            is_await,
                        });
                    }
                };
                return Ok(Statement::ForOf {
                    offset: self.previous_offset(),
                    kind,
                    name,
                    head_tdz,
                    head_assignment: None,
                    iterable,
                    body: Box::new(body),
                    is_await,
                });
            }
            let statement =
                self.declaration_after_binding_with_initializer(kind, pattern, legacy_initializer)?;
            self.require(&TokenKind::Semicolon, "expected ';' after for initializer")?;
            Some(Box::new(statement))
        } else {
            let covers_before = self.pending_covers;
            // The left side may be a destructuring pattern (`for ({ a = 1 } of xs)`),
            // which is known only once `in` or `of` follows.
            let starts_with_let = self.at(&TokenKind::Let);
            let starts_with_async = self.at_contextual("async");
            self.pattern_candidate = true;
            let expression = self.expression()?;
            let covers = self.pending_covers.saturating_sub(covers_before);
            if self.take(&TokenKind::In) {
                self.no_in = false;
                let iterable = self.expression()?;
                self.validate_assignment_target(&expression)?;
                if covers != pattern_cover_count(&expression) {
                    return Err(self.error("invalid object property outside an assignment pattern"));
                }
                self.pending_covers = self.pending_covers.saturating_sub(covers);
                self.require(&TokenKind::RightParen, "expected ')' after for-in clauses")?;
                self.loop_depth = self.loop_depth.saturating_add(1);
                let body = self.statement_in(BodyPosition::LoopBody);
                self.loop_depth = self.loop_depth.saturating_sub(1);
                let offset = self.previous_offset();
                let body = body?;
                if !matches!(expression, Expr::Object { .. } | Expr::Array { .. }) {
                    return Ok(Statement::ForInExpr {
                        offset,
                        target: expression,
                        iterable,
                        body: Box::new(body),
                    });
                }
                // A pattern target is assigned from one temporary at the top of
                // each iteration, as the for-of form below does.
                let temporary = format!("\0for_in_expr_{}", self.cursor);
                let assign = Expr::Assignment {
                    target: Box::new(expression),
                    value: Box::new(Expr::Identifier(temporary.clone())),
                    offset,
                    parenthesized_target: false,
                };
                return Ok(Statement::ForIn {
                    offset,
                    kind: VariableKind::Var,
                    name: temporary,
                    head_tdz: Vec::new(),
                    head_assignment: Some(Box::new(assign)),
                    iterable,
                    body: Box::new(body),
                });
            }
            if self.at_contextual("of") && !self.current().escaped {
                // `for (async of …)` is not a for-of head: the head may not begin with
                // the unescaped identifier `async` (ECMA-262 14.7.5.1). A parenthesized
                // `(async)` is not the bare identifier, so it is still allowed.
                if starts_with_let {
                    return Err(self.error("for-of head may not begin with let"));
                }
                if !is_await
                    && starts_with_async
                    && matches!(&expression, Expr::Identifier(name) if name == "async")
                {
                    return Err(self.error("for-of head may not begin with async"));
                }
                // `for (LHS of iterable)` with an assignment target, which may be
                // a destructuring pattern. The loop binds one temporary, and the
                // body first assigns the pattern from it, so the target is
                // evaluated and written each iteration as the spec requires.
                self.advance();
                self.no_in = false;
                self.validate_assignment_target(&expression)?;
                if covers != pattern_cover_count(&expression) {
                    return Err(self.error("invalid object property outside an assignment pattern"));
                }
                self.pending_covers = self.pending_covers.saturating_sub(covers);
                let iterable = self.assignment()?;
                self.require(&TokenKind::RightParen, "expected ')' after for-of clauses")?;
                self.loop_depth = self.loop_depth.saturating_add(1);
                let body = self.statement_in(BodyPosition::LoopBody);
                self.loop_depth = self.loop_depth.saturating_sub(1);
                let offset = self.previous_offset();
                let temporary = format!("\0for_of_expr_{}", self.cursor);
                let assign = Expr::Assignment {
                    target: Box::new(expression),
                    value: Box::new(Expr::Identifier(temporary.clone())),
                    offset,
                    parenthesized_target: false,
                };
                return Ok(Statement::ForOf {
                    offset,
                    kind: VariableKind::Var,
                    name: temporary,
                    head_tdz: Vec::new(),
                    head_assignment: Some(Box::new(assign)),
                    iterable,
                    body: Box::new(body?),
                    is_await,
                });
            }
            if covers > 0 {
                return Err(self.error("invalid object property outside an assignment pattern"));
            }
            self.require(&TokenKind::Semicolon, "expected ';' after for initializer")?;
            Some(Box::new(Statement::Expression(expression)))
        };
        self.no_in = false;
        let condition = if self.take(&TokenKind::Semicolon) {
            None
        } else {
            let condition = self.expression()?;
            self.require(&TokenKind::Semicolon, "expected ';' after for condition")?;
            Some(condition)
        };
        let update = if self.at(&TokenKind::RightParen) {
            None
        } else {
            Some(self.expression()?)
        };
        self.require(&TokenKind::RightParen, "expected ')' after for clauses")?;
        self.loop_depth = self.loop_depth.saturating_add(1);
        let body = self.statement_in(BodyPosition::LoopBody);
        self.loop_depth = self.loop_depth.saturating_sub(1);
        let body = body?;
        let head_names = match initializer.as_deref() {
            Some(Statement::Variable { kind, name, .. }) if *kind != VariableKind::Var => {
                vec![name.clone()]
            }
            Some(Statement::VariableList {
                kind, declarations, ..
            }) if *kind != VariableKind::Var => declarations
                .iter()
                .flat_map(|(target, _)| target.names())
                .collect(),
            _ => Vec::new(),
        };
        validate_head_against_body(&head_names, &body)?;
        Ok(Statement::For {
            offset: self.previous_offset(),
            initializer,
            condition,
            update,
            body: Box::new(body),
        })
    }

    fn try_statement(&mut self) -> Result<Statement, JsError> {
        let body = self.required_block("expected '{' after try")?;
        let catch = if self.take(&TokenKind::Catch) {
            let parameter = if self.take(&TokenKind::LeftParen) {
                let target = if self.at(&TokenKind::LeftBrace) || self.at(&TokenKind::LeftBracket) {
                    BindingTarget::Pattern(self.binding_pattern()?)
                } else {
                    let TokenKind::Identifier(name) = self.advance().kind else {
                        return Err(self.error("expected catch parameter"));
                    };
                    BindingTarget::Name(name.into_owned())
                };
                // The parameter's names are bound once each, and are valid binding names here (ECMA-262 14.15.1).
                let mut bound = BTreeSet::new();
                for name in target.names() {
                    self.check_contextual_binding(&name)?;
                    if !bound.insert(name) {
                        return Err(self.error("catch parameter names must be distinct"));
                    }
                }
                self.require(&TokenKind::RightParen, "expected ')' after catch parameter")?;
                Some(target)
            } else {
                None
            };
            let body = self.required_block("expected '{' after catch")?;
            if let Some(target) = &parameter {
                let names = target.names();
                validate_catch_body(&names, &body)?;
                // Annex B's var redeclaration exception applies only to a
                // BindingIdentifier, not a destructuring catch parameter.
                if matches!(target, BindingTarget::Pattern(_)) {
                    let mut vars = BTreeSet::new();
                    for statement in &body {
                        collect_var_names(statement, &mut vars);
                    }
                    if names.iter().any(|name| vars.contains(name)) {
                        return Err(self.error(
                            "var declaration conflicts with a destructuring catch parameter",
                        ));
                    }
                }
            }
            Some(CatchClause { parameter, body })
        } else {
            None
        };
        let finally = if self.take(&TokenKind::Finally) {
            Some(self.required_block("expected '{' after finally")?)
        } else {
            None
        };
        if catch.is_none() && finally.is_none() {
            return Err(self.error("try requires catch or finally"));
        }
        Ok(Statement::Try {
            offset: self.previous_offset(),
            body,
            catch,
            finally,
        })
    }

    fn required_block(&mut self, message: &str) -> Result<Vec<Statement>, JsError> {
        self.require(&TokenKind::LeftBrace, message)?;
        let statements = self.statement_list(true)?;
        self.require(&TokenKind::RightBrace, "expected '}' after block")?;
        Ok(statements)
    }

    /// `yield`, `yield value`, `yield* iterable` (ECMA-262 15.5). A
    /// `YieldExpression` is an `AssignmentExpression`, so it can never be the
    /// operand of an operator: `void yield` is not a `YieldExpression`.
    fn yield_expression(&mut self) -> Result<Expr, JsError> {
        if self.in_parameters {
            return Err(self.error("yield expression is not allowed in formal parameters"));
        }
        let offset = self.current().offset;
        self.advance();
        let delegate = !self.current().after_newline && self.take(&TokenKind::Star);
        let terminated = self.current().after_newline
            || matches!(
                self.current().kind,
                TokenKind::Semicolon
                    | TokenKind::Comma
                    | TokenKind::RightParen
                    | TokenKind::RightBracket
                    | TokenKind::RightBrace
                    | TokenKind::Colon
                    | TokenKind::Question
                    | TokenKind::Dot
                    | TokenKind::Eof
            );
        let argument = if terminated && !delegate {
            None
        } else {
            Some(Box::new(self.assignment()?))
        };
        Ok(Expr::Yield {
            argument,
            delegate,
            offset,
        })
    }

    fn assignment(&mut self) -> Result<Expr, JsError> {
        let pattern_candidate = std::mem::take(&mut self.pattern_candidate);
        if self.in_generator
            && matches!(&self.current().kind, TokenKind::Identifier(name) if name == "yield")
        {
            return self.yield_expression();
        }
        if let Some(arrow) = self.arrow_function()? {
            return Ok(arrow);
        }
        let parenthesized_target = self.at(&TokenKind::LeftParen);
        let covers_before = self.pending_covers;
        let target = self.conditional()?;
        let covers = self.pending_covers.saturating_sub(covers_before);
        if self.take(&TokenKind::Equal) {
            // Only a plain `=` makes its left side a pattern, and each cover
            // member must sit in a pattern position of that left side.
            if covers != pattern_cover_count(&target) {
                return Err(self.error("invalid object property outside an assignment pattern"));
            }
            self.pending_covers = self.pending_covers.saturating_sub(covers);
            return self.assignment_value(target, None, parenthesized_target);
        }
        // Pattern-only members must belong to a destructuring pattern.
        let operator = match self.current().kind {
            TokenKind::PlusEqual => BinaryOp::Add,
            TokenKind::MinusEqual => BinaryOp::Subtract,
            TokenKind::StarStarEqual => BinaryOp::Exponentiate,
            TokenKind::StarEqual => BinaryOp::Multiply,
            TokenKind::SlashEqual => BinaryOp::Divide,
            TokenKind::PercentEqual => BinaryOp::Remainder,
            TokenKind::AmpersandEqual => BinaryOp::BitwiseAnd,
            TokenKind::CaretEqual => BinaryOp::BitwiseXor,
            TokenKind::PipeEqual => BinaryOp::BitwiseOr,
            TokenKind::LeftShiftEqual => BinaryOp::LeftShift,
            TokenKind::RightShiftEqual => BinaryOp::RightShift,
            TokenKind::UnsignedRightShiftEqual => BinaryOp::UnsignedRightShift,
            TokenKind::AndAndEqual => BinaryOp::LogicalAnd,
            TokenKind::OrOrEqual => BinaryOp::LogicalOr,
            TokenKind::QuestionQuestionEqual => BinaryOp::Nullish,
            _ if covers == 0 || pattern_candidate => return Ok(target),
            _ => return Err(self.error("invalid object property outside an assignment pattern")),
        };
        if covers > 0 {
            return Err(self.error("invalid object property outside an assignment pattern"));
        }
        self.cursor += 1;
        match operator {
            BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::Nullish => {
                self.logical_assignment_value(target, operator)
            }
            _ => self.assignment_value(target, Some(operator), parenthesized_target),
        }
    }

    /// `x &&= y`, `x ||= y`, `x ??= y`: a short-circuit assignment whose
    /// right-hand side only evaluates (and writes) when the current value
    /// fails to short-circuit.
    fn logical_assignment_value(
        &mut self,
        target: Expr,
        operator: BinaryOp,
    ) -> Result<Expr, JsError> {
        // Logical assignments require an ordinary simple reference; the
        // Annex B CallExpression exception does not extend to them.
        if !is_simple_target(&target) {
            return Err(self.error("invalid logical assignment target"));
        }
        self.validate_simple_target(&target)?;
        let value = self.assignment()?;
        Ok(Expr::LogicalAssignment {
            offset: self.previous_offset(),
            target: Box::new(target),
            operator,
            value: Box::new(value),
        })
    }

    /// The lexer marks the opening parenthesis of a `(...) =>` head. This
    /// avoids parsing `(x = expr)` as a default initializer and then reparsing
    /// it as an assignment, which doubles the work at each level of nesting.
    fn arrow_function(&mut self) -> Result<Option<Expr>, JsError> {
        let is_async_arrow = match &self.current().kind {
            TokenKind::LeftParen if self.current().arrow_parameters => false,
            TokenKind::Identifier(_) if matches!(self.peek_kind(1), Some(TokenKind::Arrow)) => {
                false
            }
            TokenKind::Identifier(name) if name == "async" && !self.current().escaped => {
                let Some(next) = self.tokens.get(self.cursor + 1) else {
                    return Ok(None);
                };
                if next.after_newline
                    || !(next.arrow_parameters
                        || matches!(next.kind, TokenKind::Identifier(_))
                            && matches!(self.peek_kind(2), Some(TokenKind::Arrow)))
                {
                    return Ok(None);
                }
                true
            }
            _ => return Ok(None),
        };
        let start = self.current().offset;
        if is_async_arrow {
            self.advance();
        }
        let FormalParameters {
            names: parameters,
            patterns,
            mut markers,
        } = if self.at(&TokenKind::LeftParen) {
            self.formal_parameters()?
        } else {
            let TokenKind::Identifier(name) = self.advance().kind else {
                return Err(self.error("expected an arrow parameter name"));
            };
            self.check_contextual_binding(&name)?;
            FormalParameters {
                names: vec![name.into_owned()],
                ..FormalParameters::default()
            }
        };
        if self.current().after_newline {
            return Err(self.error("line terminator is not allowed before =>"));
        }
        self.require(&TokenKind::Arrow, "expected '=>' after arrow parameters")?;

        // All non-simple lists have already had duplicate names checked by
        // formal_parameters. Arrows also reject duplicate simple names.
        if is_simple_parameter_list(&parameters) && has_duplicate_parameter(&parameters) {
            return Err(self.error("duplicate parameter name in an arrow function"));
        }
        if is_async_arrow {
            let mut bound_names = Vec::new();
            let mut expressions = Vec::new();
            for (_, _, pattern) in &patterns {
                collect_binding_names(pattern, &mut bound_names);
                push_pattern_parts(pattern, &mut expressions);
            }
            if parameters
                .iter()
                .any(|name| parameter_binding_name(name) == "await")
                || bound_names.iter().any(|name| name == "await")
            {
                return Err(self.error("await cannot be a parameter of an async arrow function"));
            }
            for marker in &markers {
                if let Statement::ParameterDefault { value, .. } = marker {
                    expressions.push(value);
                }
            }
            if expressions
                .into_iter()
                .any(|value| reaches_in_context(value, is_await_reference))
            {
                return Err(
                    self.error("await cannot be used in an async arrow function's parameters")
                );
            }
        }

        // An arrow function has no `yield`, and its `await` is its own: it is
        // an operator only in an async arrow.
        let previous_async = std::mem::replace(&mut self.in_async, is_async_arrow);
        let previous_generator = std::mem::replace(&mut self.in_generator, false);
        let previous_parameters = std::mem::replace(&mut self.in_parameters, false);
        // An arrow body is a jump target of its own, like any function body.
        let previous_labels = std::mem::take(&mut self.labels);
        let previous_switch_depth = std::mem::replace(&mut self.switch_depth, 0);
        // The parameters above keep the static block's `await` restriction; the
        // body does not (ECMA-262 15.7.1).
        let previous_static_await = std::mem::replace(&mut self.static_block_await, false);
        let mut strict = self.strict;
        let body = if self.take(&TokenKind::LeftBrace) {
            let previous_function_depth = self.function_depth;
            let previous_loop_depth = self.loop_depth;
            let previous_strict = self.strict;
            let body_strict = previous_strict || self.prologue_is_strict(self.cursor)?;
            self.function_depth = self.function_depth.saturating_add(1);
            self.loop_depth = 0;
            self.strict = body_strict;
            let body = self.in_allowed(|parser| parser.statement_list(true));
            strict = self.strict;
            self.function_depth = previous_function_depth;
            self.loop_depth = previous_loop_depth;
            self.strict = previous_strict;
            body.and_then(|body| {
                self.require(
                    &TokenKind::RightBrace,
                    "expected '}' after arrow function body",
                )?;
                Ok(body)
            })
        } else {
            self.assignment()
                .map(|value| vec![Statement::Return(Some(value))])
        };
        self.in_async = previous_async;
        self.in_generator = previous_generator;
        self.in_parameters = previous_parameters;
        self.labels = previous_labels;
        self.switch_depth = previous_switch_depth;
        self.static_block_await = previous_static_await;
        let mut body = body?;
        if !is_simple_parameter_list(&parameters) && has_use_strict_directive(&body) {
            return Err(self.error("'use strict' is not allowed with non-simple parameters"));
        }
        if has_use_strict_directive(&body) {
            validate_strict_parameters(&parameters)?;
            validate_strict_statements(&body)?;
        }
        let offset = self.previous_offset();
        for (index, temporary, pattern) in patterns {
            let mut declarations = Vec::new();
            Self::lower_declarator(pattern, Expr::Identifier(temporary), &mut declarations);
            markers.push(Statement::ParameterPattern {
                index,
                declarations,
                offset,
            });
        }
        if !markers.is_empty() {
            markers.extend(body);
            body = markers;
        }
        validate_declaration_conflicts(&body, true, self.strict)?;
        validate_parameters_against_body(&parameters, &body)?;
        Ok(Some(Expr::Arrow {
            offset: self.previous_offset(),
            parameters: parameters.into_boxed_slice(),
            body: body.into(),
            is_async: is_async_arrow,
            strict,
            source: Box::new(self.source_span(start)),
        }))
    }

    fn assignment_value(
        &mut self,
        target: Expr,
        operator: Option<BinaryOp>,
        parenthesized_target: bool,
    ) -> Result<Expr, JsError> {
        // Only a plain `=` takes a destructuring pattern (ECMA-262 13.15).
        let simple_or_legacy = is_simple_target(&target)
            || (!self.strict && matches!(&target, Expr::Call { .. }) && !is_import_call(&target));
        if operator.is_some() && !simple_or_legacy {
            return Err(self.error("invalid compound assignment target"));
        }
        // A parenthesized literal is a PrimaryExpression, not an ObjectLiteral or
        // ArrayLiteral, so it cannot become a destructuring pattern (ECMA-262 13.15.1).
        if parenthesized_target && matches!(target, Expr::Array { .. } | Expr::Object { .. }) {
            return Err(self.error("a parenthesized literal is not a destructuring pattern"));
        }
        self.validate_assignment_target(&target)?;
        let value = self.assignment()?;
        Ok(match operator {
            Some(operator) => Expr::CompoundAssignment {
                offset: self.previous_offset(),
                target: Box::new(target),
                operator,
                value: Box::new(value),
            },
            None => Expr::Assignment {
                offset: self.previous_offset(),
                target: Box::new(target),
                value: Box::new(value),
                parenthesized_target,
            },
        })
    }

    fn validate_assignment_target(&self, target: &Expr) -> Result<(), JsError> {
        match target {
            Expr::Array { .. } | Expr::Object { .. } => {
                self.validate_destructuring_target(target, false)
            }
            // Annex B: a call expression is a web-compat assignment target
            // only in sloppy code. Its evaluation throws a ReferenceError
            // before RHS evaluation, after performing the original call.
            Expr::Call { .. } if !self.strict && !is_import_call(target) => Ok(()),
            _ if is_simple_target(target) => self.validate_simple_target(target),
            _ => Err(self.error("invalid assignment target")),
        }
    }

    /// In strict code `eval` and `arguments` are not assignment targets
    /// (ECMA-262 13.15.1.1), whether assigned alone or inside a pattern.
    fn validate_simple_target(&self, target: &Expr) -> Result<(), JsError> {
        match target {
            Expr::Identifier(name) if self.strict && (name == "eval" || name == "arguments") => {
                Err(self.error("assignment to eval or arguments in strict code"))
            }
            // `import.meta` is not a reference, so it cannot be assigned (ECMA-262 13.15.1).
            Expr::Identifier(name) if name == IMPORT_META_BINDING => {
                Err(self.error("import.meta cannot be assigned"))
            }
            _ => Ok(()),
        }
    }

    /// A target of a destructuring assignment pattern (ECMA-262 13.15.5). A
    /// default (`target = value`) is allowed only where the grammar takes an
    /// `AssignmentElement`, not in a rest element.
    fn validate_destructuring_target(
        &self,
        target: &Expr,
        allow_default: bool,
    ) -> Result<(), JsError> {
        match target {
            Expr::Array {
                elements,
                trailing_comma,
            } => self.validate_array_pattern(elements, *trailing_comma),
            Expr::Object {
                properties,
                trailing_comma,
            } => self.validate_object_pattern(properties, *trailing_comma),
            Expr::Assignment { target: inner, .. } if allow_default => {
                self.validate_destructuring_target(inner, false)
            }
            _ if is_simple_target(target) => self.validate_simple_target(target),
            _ => Err(self.error("invalid destructuring assignment target")),
        }
    }

    /// Array pattern elements: a rest element is the last one and has no
    /// initializer or trailing comma (ECMA-262 13.15.5).
    fn validate_array_pattern(
        &self,
        elements: &[Expr],
        trailing_comma: bool,
    ) -> Result<(), JsError> {
        for (index, element) in elements.iter().enumerate() {
            match element {
                Expr::Spread(rest) => {
                    if trailing_comma || index + 1 != elements.len() {
                        return Err(self.error("rest element must be last in a pattern"));
                    }
                    self.validate_destructuring_target(rest, false)?;
                }
                Expr::Elision => {}
                _ => self.validate_destructuring_target(element, true)?,
            }
        }
        Ok(())
    }

    /// Object pattern properties: a rest property is the last one and takes a
    /// simple target only.
    fn validate_object_pattern(
        &self,
        properties: &[ObjectProperty],
        trailing_comma: bool,
    ) -> Result<(), JsError> {
        for (index, property) in properties.iter().enumerate() {
            if property.method || property.accessor.is_some() {
                return Err(self.error("a method cannot be an assignment target"));
            }
            if property.key == PropertyKey::Spread {
                if trailing_comma || index + 1 != properties.len() {
                    return Err(self.error("rest property must be last in a pattern"));
                }
                if !is_simple_target(&property.value) {
                    return Err(self.error("rest property target must be a simple target"));
                }
                self.validate_simple_target(&property.value)?;
            } else {
                self.validate_destructuring_target(&property.value, true)?;
            }
        }
        Ok(())
    }

    fn conditional(&mut self) -> Result<Expr, JsError> {
        let condition = self.nullish()?;
        if !self.take(&TokenKind::Question) {
            return Ok(condition);
        }
        let consequent = self.in_allowed(Self::assignment)?;
        self.require(&TokenKind::Colon, "expected ':' in conditional expression")?;
        let alternate = self.assignment()?;
        Ok(Expr::Conditional {
            offset: self.previous_offset(),
            condition: Box::new(condition),
            consequent: Box::new(consequent),
            alternate: Box::new(alternate),
        })
    }

    /// `ShortCircuitExpression` (ECMA-262 13.13): a `||` chain or a `??` chain. A
    /// `CoalesceExpression`'s operands are `BitwiseORExpression`s, so `??` cannot be
    /// combined with an unparenthesized `&&` or `||` (an early error). The first
    /// operand is therefore parsed at the bitwise level, and the chain that
    /// follows is decided by the operator that comes next.
    fn nullish(&mut self) -> Result<Expr, JsError> {
        let first = self.bitwise_or()?;
        if self.at(&TokenKind::QuestionQuestion) {
            let mut expression = first;
            while self.take(&TokenKind::QuestionQuestion) {
                let right = self.bitwise_or()?;
                expression = Expr::Binary {
                    offset: self.previous_offset(),
                    operator: BinaryOp::Nullish,
                    left: Box::new(expression),
                    right: Box::new(right),
                };
            }
            if self.at(&TokenKind::AndAnd) || self.at(&TokenKind::OrOr) {
                return Err(self.error("?? cannot be combined with && or || without parentheses"));
            }
            return Ok(expression);
        }
        let expression = self.logical_and_rest(first)?;
        let expression = self.logical_or_rest(expression)?;
        if self.at(&TokenKind::QuestionQuestion) {
            return Err(self.error("?? cannot be combined with && or || without parentheses"));
        }
        Ok(expression)
    }

    /// The `&&` operators after an already parsed left operand (ECMA-262 13.13).
    fn logical_and_rest(&mut self, mut expression: Expr) -> Result<Expr, JsError> {
        while self.take(&TokenKind::AndAnd) {
            let right = self.bitwise_or()?;
            expression = Expr::Binary {
                offset: self.previous_offset(),
                operator: BinaryOp::LogicalAnd,
                left: Box::new(expression),
                right: Box::new(right),
            };
        }
        Ok(expression)
    }

    /// The `||` operators after an already parsed left operand (ECMA-262 13.13).
    fn logical_or_rest(&mut self, mut expression: Expr) -> Result<Expr, JsError> {
        while self.take(&TokenKind::OrOr) {
            let right = self.logical_and()?;
            expression = Expr::Binary {
                offset: self.previous_offset(),
                operator: BinaryOp::LogicalOr,
                left: Box::new(expression),
                right: Box::new(right),
            };
        }
        Ok(expression)
    }

    fn logical_and(&mut self) -> Result<Expr, JsError> {
        let first = self.bitwise_or()?;
        self.logical_and_rest(first)
    }

    /// Use precedence climbing for the left-associative binary productions
    /// (ECMA-262 13.7–13.12). A simple operand goes directly to exponentiation.
    /// Short-circuiting, coalescing and right-associative exponentiation keep
    /// their separate grammar rules.
    fn bitwise_or(&mut self) -> Result<Expr, JsError> {
        self.binary_expression(1)
    }

    fn binary_expression(&mut self, minimum: u8) -> Result<Expr, JsError> {
        const RELATIONAL: u8 = 5;
        let mut expression = match &self.current().kind {
            // A private identifier may begin a RelationalExpression. Its
            // right operand is a ShiftExpression (e.g. `#x in a + b`).
            TokenKind::PrivateName(name)
                if minimum <= RELATIONAL
                    && !self.no_in
                    && matches!(self.peek_kind(1), Some(TokenKind::In)) =>
            {
                let offset = self.current().offset;
                let name = name.to_string();
                self.private_reference(&name, offset)?;
                self.advance();
                self.advance();
                Expr::PrivateIn {
                    name,
                    object: Box::new(self.binary_expression(RELATIONAL + 1)?),
                    offset,
                }
            }
            _ => self.exponent()?,
        };
        loop {
            let (precedence, operator) = match self.current().kind {
                TokenKind::Pipe => (1, BinaryOp::BitwiseOr),
                TokenKind::Caret => (2, BinaryOp::BitwiseXor),
                TokenKind::Ampersand => (3, BinaryOp::BitwiseAnd),
                TokenKind::EqualEqualEqual => (4, BinaryOp::StrictEqual),
                TokenKind::BangEqualEqual => (4, BinaryOp::StrictNotEqual),
                TokenKind::EqualEqual => (4, BinaryOp::Equal),
                TokenKind::BangEqual => (4, BinaryOp::NotEqual),
                TokenKind::LessEqual => (RELATIONAL, BinaryOp::LessEqual),
                TokenKind::GreaterEqual => (RELATIONAL, BinaryOp::GreaterEqual),
                TokenKind::Less => (RELATIONAL, BinaryOp::Less),
                TokenKind::Greater => (RELATIONAL, BinaryOp::Greater),
                TokenKind::Instanceof => (RELATIONAL, BinaryOp::Instanceof),
                TokenKind::In if !self.no_in => (RELATIONAL, BinaryOp::In),
                TokenKind::LeftShift => (6, BinaryOp::LeftShift),
                TokenKind::RightShift => (6, BinaryOp::RightShift),
                TokenKind::UnsignedRightShift => (6, BinaryOp::UnsignedRightShift),
                TokenKind::Plus => (7, BinaryOp::Add),
                TokenKind::Minus => (7, BinaryOp::Subtract),
                TokenKind::Star => (8, BinaryOp::Multiply),
                TokenKind::Slash => (8, BinaryOp::Divide),
                TokenKind::Percent => (8, BinaryOp::Remainder),
                _ => break,
            };
            if precedence < minimum {
                break;
            }
            self.advance();
            let right = self.binary_expression(precedence + 1)?;
            expression = Expr::Binary {
                offset: self.previous_offset(),
                operator,
                left: Box::new(expression),
                right: Box::new(right),
            };
        }
        Ok(expression)
    }

    fn exponent(&mut self) -> Result<Expr, JsError> {
        // The base of `**` is an UpdateExpression, so a unary operator or `await` in
        // front of it must be parenthesized (ECMA-262 13.6.1).
        let unary_base = self.at_unary_operator();
        let left = self.unary()?;
        if !self.at(&TokenKind::StarStar) {
            return Ok(left);
        }
        if unary_base {
            return Err(
                self.error("a unary expression cannot be the base of ** without parentheses")
            );
        }
        self.advance();
        Ok(Expr::Binary {
            offset: self.previous_offset(),
            operator: BinaryOp::Exponentiate,
            left: Box::new(left),
            right: Box::new(self.exponent()?),
        })
    }

    /// Whether the token at the cursor starts a unary expression that is not an
    /// update expression: a prefix operator other than `++`/`--`, or `await`
    /// in async code.
    fn at_unary_operator(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Bang
                | TokenKind::Delete
                | TokenKind::Typeof
                | TokenKind::Void
                | TokenKind::Plus
                | TokenKind::Minus
                | TokenKind::Tilde
        ) || (self.in_async
            && !self.current().escaped
            && matches!(&self.current().kind, TokenKind::Identifier(name) if name == "await"))
    }

    fn unary(&mut self) -> Result<Expr, JsError> {
        if self.in_async
            && !self.current().escaped
            && matches!(&self.current().kind, TokenKind::Identifier(name) if name == "await")
        {
            // `await` has unary-expression precedence (ECMA-262 §15.8).
            if self.in_parameters {
                return Err(self.error("await expression is not allowed in formal parameters"));
            }
            self.advance();
            return Ok(Expr::Await(Box::new(self.unary()?)));
        }
        let operator = match self.current().kind {
            TokenKind::PlusPlus | TokenKind::MinusMinus => {
                let operator = if self.at(&TokenKind::PlusPlus) {
                    BinaryOp::Add
                } else {
                    BinaryOp::Subtract
                };
                self.cursor += 1;
                let target = self.unary()?;
                self.validate_assignment_target(&target)?;
                return Ok(Expr::Update {
                    offset: self.previous_offset(),
                    target: Box::new(target),
                    operator,
                    prefix: true,
                });
            }
            TokenKind::Bang => Some(UnaryOp::Not),
            TokenKind::Delete => Some(UnaryOp::Delete),
            TokenKind::Typeof => Some(UnaryOp::Typeof),
            TokenKind::Void => Some(UnaryOp::Void),
            TokenKind::Plus => Some(UnaryOp::Plus),
            TokenKind::Minus => Some(UnaryOp::Minus),
            TokenKind::Tilde => Some(UnaryOp::BitwiseNot),
            _ => None,
        };
        if let Some(operator) = operator {
            self.cursor += 1;
            let operand = self.unary()?;
            // ECMA-262 13.5.1.1: a private reference cannot be deleted. Parentheses
            // leave no node, so `delete (this.#x)` is caught here too.
            if operator == UnaryOp::Delete && matches!(operand, Expr::PrivateMember { .. }) {
                return Err(self.error("private fields cannot be deleted"));
            }
            return Ok(Expr::Unary {
                offset: self.previous_offset(),
                operator,
                operand: Box::new(operand),
            });
        }
        if self.take(&TokenKind::New) {
            // NewExpression ::= new NewExpression | MemberExpression.
            // Consecutive `new` operators are right-associative. Count them
            // rather than recursing, and consume each inner argument list
            // before the next outer construction (not as a normal call).
            let mut pending = 1usize;
            while self.take(&TokenKind::New) {
                pending += 1;
            }
            let mut target = if self.take(&TokenKind::Dot) {
                // The innermost `new.target` is a MetaProperty, not a
                // constructor operator; any outer `new`s still apply to it.
                let escaped = self.current().escaped;
                let property = self.member_name()?;
                if property != "target" || escaped {
                    return Err(self.error("expected 'new.target'"));
                }
                if !self.new_target_allowed {
                    return Err(self.error("new.target is only allowed inside functions"));
                }
                pending -= 1;
                Expr::NewTarget
            } else {
                // A bare import call is not a MemberExpression, whereas a
                // parenthesized one is a PrimaryExpression.
                let starts_with_import =
                    matches!(&self.current().kind, TokenKind::Identifier(name) if name == "import");
                let primary = self.primary()?;
                if starts_with_import && is_import_call(&primary) {
                    return Err(self.error("'new' cannot be applied to an import call"));
                }
                primary
            };
            while pending > 0 {
                // Member access after an inner construction belongs to the
                // following outer constructor: new new A().B(c).
                loop {
                    if self.take(&TokenKind::Dot) {
                        let property = self.member_name()?;
                        target = Expr::Member {
                            offset: self.previous_offset(),
                            object: Box::new(target),
                            property,
                        };
                    } else if self.take(&TokenKind::LeftBracket) {
                        let property = self.in_allowed(Self::expression)?;
                        self.require(
                            &TokenKind::RightBracket,
                            "expected ']' after computed property",
                        )?;
                        target = computed_member(target, property, self.previous_offset());
                    } else if matches!(self.current().kind, TokenKind::Template(_)) {
                        // MemberExpression TemplateLiteral binds inside a
                        // pending new: new tag`x`(arg) constructs the result
                        // of the tag, rather than tagging a constructed object.
                        let token = self.advance();
                        let TokenKind::Template(parts) = token.kind else {
                            unreachable!("checked above");
                        };
                        target = self.tagged_template(target, parts, token.offset)?;
                    } else {
                        break;
                    }
                }
                let (call_offset, arguments) = if self.at(&TokenKind::LeftParen) {
                    let offset = self.previous_offset();
                    self.advance();
                    (offset, self.arguments_after_left_paren()?)
                } else {
                    (self.previous_offset(), Vec::new())
                };
                target = Expr::New {
                    offset: call_offset,
                    constructor: Box::new(target),
                    arguments,
                };
                pending -= 1;
            }
            return self.postfix_tail(target);
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Expr, JsError> {
        let expression = self.primary()?;
        let expression = self.postfix_tail(expression)?;
        // [no LineTerminator here] (ECMA-262 13.4): a line terminator before
        // the operator ends the statement, so `a` then `++b` is two statements.
        let operator = if self.current().after_newline {
            None
        } else if self.take(&TokenKind::PlusPlus) {
            Some(BinaryOp::Add)
        } else if self.take(&TokenKind::MinusMinus) {
            Some(BinaryOp::Subtract)
        } else {
            None
        };
        if let Some(operator) = operator {
            self.validate_assignment_target(&expression)?;
            Ok(Expr::Update {
                offset: self.previous_offset(),
                target: Box::new(expression),
                operator,
                prefix: false,
            })
        } else {
            Ok(expression)
        }
    }

    fn postfix_tail(&mut self, mut expression: Expr) -> Result<Expr, JsError> {
        let mut optional = false;
        loop {
            if self.take(&TokenKind::QuestionDot) {
                optional = true;
                expression = Expr::OptionalGuard(Box::new(expression));
                if self.at(&TokenKind::LeftParen) {
                    // The call site is the end of the callee, matching what a
                    // browser reports for an error raised while resolving a
                    // bare identifier call (`boom()` points at `boom`). `take`
                    // does not move `previous_offset`, so a node built after
                    // the arguments would point inside the last argument.
                    let call_offset = self.previous_offset();
                    self.advance();
                    let arguments = self.arguments_after_left_paren()?;
                    expression = Expr::Call {
                        offset: call_offset,
                        callee: Box::new(expression),
                        arguments,
                        strict: self.strict,
                    };
                } else if self.take(&TokenKind::LeftBracket) {
                    // `MemberExpression [ Expression ]` admits a comma expression.
                    let property = self.in_allowed(Self::expression)?;
                    self.require(
                        &TokenKind::RightBracket,
                        "expected ']' after computed property",
                    )?;
                    expression = computed_member(expression, property, self.previous_offset());
                } else if let TokenKind::PrivateName(name) = &self.current().kind {
                    let name = name.to_string();
                    self.private_reference(&name, self.current().offset)?;
                    self.advance();
                    expression = Expr::PrivateMember {
                        offset: self.previous_offset(),
                        object: Box::new(expression),
                        name,
                    };
                } else {
                    let property = self.member_name()?;
                    expression = Expr::Member {
                        offset: self.previous_offset(),
                        object: Box::new(expression),
                        property,
                    };
                }
            } else if self.take(&TokenKind::Dot) {
                if let TokenKind::PrivateName(name) = &self.current().kind {
                    let name = name.to_string();
                    self.private_reference(&name, self.current().offset)?;
                    self.advance();
                    expression = Expr::PrivateMember {
                        offset: self.previous_offset(),
                        object: Box::new(expression),
                        name,
                    };
                    continue;
                }
                let property = self.member_name()?;
                expression = Expr::Member {
                    offset: self.previous_offset(),
                    object: Box::new(expression),
                    property,
                };
            } else if self.take(&TokenKind::LeftBracket) {
                // `MemberExpression [ Expression ]` admits a comma expression.
                let property = self.in_allowed(Self::expression)?;
                self.require(
                    &TokenKind::RightBracket,
                    "expected ']' after computed property",
                )?;
                expression = computed_member(expression, property, self.previous_offset());
            } else if self.at(&TokenKind::LeftParen) {
                // The end of the callee marks the call site (see the
                // optional-call branch above).
                let call_offset = self.previous_offset();
                self.advance();
                let arguments = self.arguments_after_left_paren()?;
                expression = Expr::Call {
                    offset: call_offset,
                    callee: Box::new(expression),
                    arguments,
                    strict: self.strict,
                };
            } else if matches!(self.current().kind, TokenKind::Template(_)) {
                if optional {
                    return Err(self.error("tagged templates are not allowed in an optional chain"));
                }
                // ECMA-262 13.3.11 `TaggedTemplate`: the tag is handed a
                // template object and the substitution values, not the
                // concatenated string an untagged template literal produces.
                let token = self.advance();
                let TokenKind::Template(parts) = token.kind else {
                    unreachable!("checked above")
                };
                expression = self.tagged_template(expression, parts, token.offset)?;
            } else {
                break;
            }
        }
        if optional {
            expression = Expr::OptionalChain(Box::new(expression));
        }
        Ok(expression)
    }

    /// Runs `parse` with the `in` operator allowed. A bracketed context such
    /// as call arguments or an import call is `[+In]` even inside a for-loop
    /// initializer, where a bare declaration initializer is `[~In]`.
    fn in_allowed<T>(
        &mut self,
        parse: impl FnOnce(&mut Self) -> Result<T, JsError>,
    ) -> Result<T, JsError> {
        let previous_no_in = std::mem::replace(&mut self.no_in, false);
        let result = parse(self);
        self.no_in = previous_no_in;
        result
    }

    fn arguments_after_left_paren(&mut self) -> Result<Vec<Expr>, JsError> {
        let mut arguments = Vec::new();
        if !self.at(&TokenKind::RightParen) {
            loop {
                let argument = self.in_allowed(|parser| {
                    if parser.take(&TokenKind::Ellipsis) {
                        Ok(Expr::Spread(Box::new(parser.assignment()?)))
                    } else {
                        parser.assignment()
                    }
                })?;
                // The default Vec growth reserves four Expr slots even for a
                // one-argument call. Look at the separator before growing.
                if arguments.is_empty() {
                    arguments.reserve_exact(if self.at(&TokenKind::Comma) { 2 } else { 1 });
                }
                arguments.push(argument);
                if !self.take(&TokenKind::Comma) || self.at(&TokenKind::RightParen) {
                    break;
                }
            }
        }
        self.require(&TokenKind::RightParen, "expected ')' after arguments")?;
        Ok(arguments)
    }

    fn primary(&mut self) -> Result<Expr, JsError> {
        let token = self.advance();
        let escaped = token.escaped;
        let legacy = token.legacy_syntax;
        match token.kind {
            TokenKind::Identifier(name)
                if name == "async" && !escaped && self.at(&TokenKind::Function) =>
            {
                self.advance();
                self.function_expression(true, token.offset)
            }
            TokenKind::Identifier(name) if name == "class" => {
                // An anonymous class may be followed by `extends`; only a
                // real identifier names the class.
                let name = if let TokenKind::Identifier(name) = self.current().kind.clone()
                    && name != "extends"
                {
                    let name = name.into_owned();
                    self.check_class_name(&name)?;
                    self.advance();
                    Some(name)
                } else {
                    None
                };
                let (super_class, elements) = self.class_tail()?;
                Ok(Expr::Class {
                    offset: self.previous_offset(),
                    name,
                    super_class,
                    elements,
                    source: Box::new(self.source_span(token.offset)),
                })
            }
            TokenKind::Identifier(name)
                if name == "import"
                    && self.module.is_some()
                    && self.at(&TokenKind::Dot)
                    && matches!(
                        self.tokens.get(self.cursor + 1),
                        Some(next)
                            if !next.escaped
                                && matches!(&next.kind, TokenKind::Identifier(meta) if meta == "meta")
                    ) =>
            {
                self.advance();
                self.advance();
                Ok(Expr::Identifier(IMPORT_META_BINDING.to_owned()))
            }
            // An escaped spelling is not the keyword (ECMA-262 12.7.2), so it is
            // refused wherever the keyword would start an import form.
            TokenKind::Identifier(name) if name == "import" && token.escaped => Err(
                JsError::syntax("'import' must not contain escape characters", token.offset),
            ),
            // `import(specifier[, options][,])` (ECMA-262 13.3.10). It is a call
            // of the host's `import`, with one or two arguments and no spread.
            TokenKind::Identifier(name) if name == "import" && self.at(&TokenKind::LeftParen) => {
                self.advance();
                let arguments = self.in_allowed(|parser| {
                    let mut arguments = vec![parser.assignment()?];
                    if parser.take(&TokenKind::Comma) && !parser.at(&TokenKind::RightParen) {
                        arguments.push(parser.assignment()?);
                        let _ = parser.take(&TokenKind::Comma);
                    }
                    Ok(arguments)
                })?;
                self.require(
                    &TokenKind::RightParen,
                    "expected ')' after import() arguments",
                )?;
                Ok(Expr::Call {
                    offset: self.previous_offset(),
                    callee: Box::new(Expr::Identifier(name.into_owned())),
                    arguments,
                    strict: self.strict,
                })
            }
            // `import.defer(specifier)` and `import.source(specifier)` (the
            // source-phase import proposals). They take exactly one argument, with
            // no trailing comma, and reach the host's `import` hook like `import()`.
            // Any other `import.` form is a syntax error, and `import.meta` is only
            // valid in modules. A bare `import` is a reserved word.
            TokenKind::Identifier(name) if name == "import" && self.at(&TokenKind::Dot) => {
                self.advance();
                let phase_token = self.advance();
                let phase = match &phase_token.kind {
                    TokenKind::Identifier(phase) if !phase_token.escaped => phase.to_string(),
                    _ => String::new(),
                };
                if phase == "meta" {
                    return Err(JsError::syntax(
                        "import.meta is only valid in modules",
                        token.offset,
                    ));
                }
                if !matches!(phase.as_str(), "defer" | "source") || !self.at(&TokenKind::LeftParen)
                {
                    return Err(JsError::syntax(
                        "'import.' must be followed by 'meta', 'defer(' or 'source('",
                        token.offset,
                    ));
                }
                let call_offset = self.current().offset;
                self.advance();
                let specifier = self.in_allowed(Self::assignment)?;
                self.require(
                    &TokenKind::RightParen,
                    "expected ')' after import.defer() or import.source() argument",
                )?;
                Ok(Expr::Call {
                    offset: call_offset,
                    callee: Box::new(Expr::Member {
                        object: Box::new(Expr::Identifier(name.into_owned())),
                        property: phase,
                        offset: token.offset,
                    }),
                    arguments: vec![specifier],
                    strict: self.strict,
                })
            }
            TokenKind::Identifier(name) if name == "import" => Err(JsError::syntax(
                "'import' must be followed by '(' or '.'",
                token.offset,
            )),
            TokenKind::Identifier(name) if name == "super" => self.super_expression(token.offset),
            TokenKind::PrivateName(name) => Err(JsError::syntax(
                format!("private name #{name} must be followed by 'in'"),
                token.offset,
            )),
            TokenKind::Identifier(name) if ALWAYS_RESERVED_NAMES.contains(&name.as_ref()) => Err(
                JsError::syntax(format!("{name} is a reserved word"), token.offset),
            ),
            // `yield` in generator code is always the operator (handled by
            // `assignment`), so reaching it here means it is not an operand.
            TokenKind::Identifier(name) if self.in_generator && name == "yield" => {
                Err(JsError::syntax(
                    "yield is not a valid identifier reference in a generator",
                    token.offset,
                ))
            }
            TokenKind::Identifier(name)
                if (self.static_block_await && name == "await")
                    || (self.static_block && name == "arguments") =>
            {
                Err(JsError::syntax(
                    format!("{name} is not allowed in a class static block"),
                    token.offset,
                ))
            }
            // `await` is reserved throughout module code and inside async code (ECMA-262
            // 13.1.1), so an identifier reference to it is refused there, even when it is
            // spelled with an escape. Outside those, an escaped `await` is an identifier.
            TokenKind::Identifier(name)
                if name == "await" && (self.module.is_some() || self.in_async) =>
            {
                Err(JsError::syntax(
                    "await is a reserved word in async and module code",
                    token.offset,
                ))
            }
            // A strict reserved word is not an IdentifierReference in strict code
            // (ECMA-262 13.1.1). `eval` and `arguments` remain ordinary references.
            TokenKind::Identifier(name)
                if self.strict && is_strict_reserved_word(&name) && name != "eval" =>
            {
                Err(JsError::syntax(
                    format!("{name} is a reserved word in strict code"),
                    token.offset,
                ))
            }
            TokenKind::Identifier(name) => Ok(Expr::Identifier(name.into_owned())),
            // `let` is a keyword only in declarations; elsewhere, in sloppy code, it is a name.
            TokenKind::Let if self.strict => Err(self.error("let is reserved in strict code")),
            TokenKind::Let => Ok(Expr::Identifier("let".to_owned())),
            TokenKind::This => Ok(Expr::This),
            // A legacy octal escape is refused in strict code (ECMA-262 B.1.2).
            TokenKind::String(_) if legacy && self.strict => Err(JsError::syntax(
                "octal escape sequence is not allowed in strict code",
                token.offset,
            )),
            TokenKind::String(value) => Ok(Expr::Literal(JsValue::String(value))),
            TokenKind::RegexLiteral(regex) => {
                let (pattern, flags) = *regex;
                // ECMA-262 §22.2.1: a regular expression literal whose pattern or
                // flags are early errors is a SyntaxError at parse time.
                crate::regex::validate_units(&pattern, &flags).map_err(|error| {
                    JsError::syntax(
                        format!("invalid regular expression /{pattern}/{flags}: {error}"),
                        token.offset,
                    )
                })?;
                Ok(Expr::RegexLiteral {
                    offset: self.previous_offset(),
                    pattern,
                    flags,
                })
            }
            TokenKind::Template(parts) => self.template_literal(parts, token.offset),
            // A legacy octal or non-octal decimal number is refused in strict code (ECMA-262 B.1.1).
            TokenKind::Number(_) if legacy && self.strict => Err(JsError::syntax(
                "legacy octal number is not allowed in strict code",
                token.offset,
            )),
            TokenKind::Number(value) => Ok(Expr::Literal(JsValue::Number(value))),
            TokenKind::BigInt(value) => Ok(Expr::Literal(JsValue::BigInt(*value))),
            TokenKind::True => Ok(Expr::Literal(JsValue::Boolean(true))),
            TokenKind::False => Ok(Expr::Literal(JsValue::Boolean(false))),
            TokenKind::Null => Ok(Expr::Literal(JsValue::Null)),
            TokenKind::Function => self.function_expression(false, token.offset),
            TokenKind::LeftBrace => self.object_literal(),
            TokenKind::LeftBracket => self.in_allowed(Self::array_literal),
            TokenKind::LeftParen => {
                // Parentheses restore normal `in` handling ([+In] context).
                let expression = self.in_allowed(Self::expression)?;
                self.require(&TokenKind::RightParen, "expected ')' after expression")?;
                Ok(expression)
            }
            _ => Err(JsError::syntax("expected an expression", token.offset)),
        }
    }

    /// `super` in primary position: `super(...)`, `super.name`, or
    /// `super[expr]`. A following call/member chain is handled by the
    /// postfix tail, which sees the resulting value expression.
    fn super_expression(&mut self, offset: usize) -> Result<Expr, JsError> {
        if self.at(&TokenKind::LeftParen) {
            if !self.super_call_allowed {
                return Err(JsError::syntax(
                    "'super()' is only valid in a derived class constructor",
                    offset,
                ));
            }
            self.advance();
            let arguments = self.arguments_after_left_paren()?;
            return Ok(Expr::SuperCall { arguments, offset });
        }
        if !self.super_property_allowed {
            return Err(JsError::syntax(
                "'super' property access is only valid in a method",
                offset,
            ));
        }
        if self.take(&TokenKind::Dot) {
            let property = self.member_name()?;
            return Ok(Expr::SuperMember { property, offset });
        }
        if self.take(&TokenKind::LeftBracket) {
            let property = self.in_allowed(Self::expression)?;
            self.require(
                &TokenKind::RightBracket,
                "expected ']' after computed super property",
            )?;
            if let Some(property) = static_property_key(&property) {
                return Ok(Expr::SuperMember { property, offset });
            }
            return Ok(Expr::SuperComputedMember {
                property: Box::new(property),
                offset,
            });
        }
        Err(JsError::syntax(
            "'super' must be followed by '(' or a property access",
            offset,
        ))
    }

    /// Parse the `[extends Base] { elements }` tail shared by class
    /// declarations and expressions, with the class name already consumed.
    fn class_tail(&mut self) -> Result<(Option<Box<Expr>>, Vec<ClassElement>), JsError> {
        // All parts of a class, including its heritage, are strict code (ECMA-262 11.2.2).
        let previous_strict = std::mem::replace(&mut self.strict, true);
        let result = self.class_tail_body();
        self.strict = previous_strict;
        result
    }

    fn class_tail_body(&mut self) -> Result<(Option<Box<Expr>>, Vec<ClassElement>), JsError> {
        let super_class = if matches!(&self.current().kind, TokenKind::Identifier(value) if value == "extends")
        {
            self.advance();
            // `extends` takes a LeftHandSideExpression: member chains and
            // calls (`extends mixin(A)`), never a bare `new`.
            Some(Box::new(self.postfix()?))
        } else {
            None
        };
        self.require(&TokenKind::LeftBrace, "expected '{' after class header")?;
        // The heritage above is evaluated outside this class's private
        // environment, so its references were recorded for the outer scope.
        self.private_references.push(Vec::new());
        let elements = self.class_elements(super_class.is_some());
        let references = self.private_references.pop().unwrap_or_default();
        let elements = elements?;
        self.require(&TokenKind::RightBrace, "expected '}' after class body")?;
        validate_class_elements(&elements)?;
        // Every part of a class is strict code, whatever the enclosing script.
        validate_strict_class(super_class.as_deref(), &elements)?;
        self.close_private_scope(&elements, references)?;
        Ok((super_class, elements))
    }

    /// The members of a class body up to, not including, its closing brace.
    fn class_elements(&mut self, derived: bool) -> Result<Vec<ClassElement>, JsError> {
        let mut elements = Vec::new();
        while !self.at(&TokenKind::RightBrace) {
            if self.at(&TokenKind::Eof) {
                return Err(self.error("unterminated class body"));
            }
            if self.take(&TokenKind::Semicolon) {
                continue;
            }
            elements.push(self.class_element(derived)?);
        }
        Ok(elements)
    }

    /// Record a `#name` reference in the innermost class body. Outside every
    /// class body there is nothing that could declare it.
    fn private_reference(&mut self, name: &str, offset: usize) -> Result<(), JsError> {
        match self.private_references.last_mut() {
            Some(references) => {
                references.push((name.to_owned(), offset));
                Ok(())
            }
            None => Err(JsError::syntax(
                "private names are only allowed in class bodies",
                offset,
            )),
        }
    }

    /// Resolve the references a finished class body made. Names it declares
    /// are satisfied here; the rest belong to the enclosing class body, and
    /// are an early error when no class body encloses this one.
    fn close_private_scope(
        &mut self,
        elements: &[ClassElement],
        references: Vec<(String, usize)>,
    ) -> Result<(), JsError> {
        let declared: BTreeSet<&str> = elements
            .iter()
            .filter_map(|element| match &element.key {
                PropertyKey::Private(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        for (name, offset) in references {
            if declared.contains(name.as_str()) {
                continue;
            }
            match self.private_references.last_mut() {
                Some(outer) => outer.push((name, offset)),
                None => {
                    return Err(JsError::syntax(
                        format!("private name #{name} is not declared in an enclosing class"),
                        offset,
                    ));
                }
            }
        }
        Ok(())
    }

    /// Parse one class body element: a method, accessor, constructor, field,
    /// or static initialization block.
    fn class_element(&mut self, derived: bool) -> Result<ClassElement, JsError> {
        let offset = self.current().offset;
        let static_start = self.current().offset;
        let mut is_static = false;
        if matches!(&self.current().kind, TokenKind::Identifier(name) if name == "static")
            && !self.current().escaped
            && class_modifier_follows(self.tokens.get(self.cursor + 1))
        {
            self.advance();
            is_static = true;
            if self.take(&TokenKind::LeftBrace) {
                let body = self.static_block_body()?;
                self.require(&TokenKind::RightBrace, "expected '}' after static block")?;
                return Ok(ClassElement {
                    key: PropertyKey::Static(PropertyNameKey::from("static")),
                    kind: ClassElementKind::StaticBlock,
                    is_static: true,
                    is_async: false,
                    is_generator: false,
                    parameters: Vec::new(),
                    body: body.into(),
                    initializer: None,
                    offset: static_start,
                    source: self.source_span(static_start),
                });
            }
        }
        // A method's text starts after `static` (ECMA-262 15.7.14 ClassElement).
        let member_start = self.current().offset;
        // `get *x` is not an accessor: the `*` cannot follow the word `get`, so
        // `get` is the element's name, and `get` then `*x` on the same line is a
        // syntax error. On a new line the `*` starts a generator element.
        let mut kind = ClassElementKind::Method;
        let next = self.tokens.get(self.cursor + 1);
        if matches!(&self.current().kind, TokenKind::Identifier(name) if name == "accessor")
            && !self.current().escaped
            && class_modifier_follows(next)
            && next.is_some_and(|token| !token.after_newline && token.kind != TokenKind::Star)
        {
            self.advance();
            kind = ClassElementKind::AutoAccessor;
        } else if matches!(&self.current().kind, TokenKind::Identifier(name) if name == "get" || name == "set")
            && !self.current().escaped
            && class_modifier_follows(next)
            && !matches!(next, Some(token) if token.kind == TokenKind::Star)
        {
            let TokenKind::Identifier(name) = self.advance().kind else {
                unreachable!("checked above");
            };
            kind = if name == "get" {
                ClassElementKind::Get
            } else {
                ClassElementKind::Set
            };
        }
        // `async [no LineTerminator here] *name`: on a new line `async` is the
        // element's own name, a field, and the next line starts a new element.
        let mut is_async = false;
        let next = self.tokens.get(self.cursor + 1);
        if matches!(kind, ClassElementKind::Method)
            && matches!(&self.current().kind, TokenKind::Identifier(name) if name == "async")
            && !self.current().escaped
            && class_modifier_follows(next)
            && next.is_some_and(|token| !token.after_newline)
        {
            self.advance();
            is_async = true;
        }
        let is_generator = self.take(&TokenKind::Star);
        let key = self.class_element_key()?;
        if self.at(&TokenKind::LeftParen) {
            if kind == ClassElementKind::AutoAccessor {
                return Err(self.error("an auto-accessor is a field, not a method"));
            }
            let is_constructor = derived
                && !is_static
                && kind == ClassElementKind::Method
                && !is_async
                && !is_generator
                && matches!(&key, PropertyKey::Static(name) if name.as_str() == "constructor");
            let (parameters, body, _) =
                self.method_tail(FunctionKind::new(is_async, is_generator), is_constructor)?;
            // A getter takes no parameters; a setter takes exactly one, which may
            // carry a default but may not be a rest parameter.
            match kind {
                ClassElementKind::Get if !parameters.is_empty() => {
                    return Err(self.error("a class getter must not have parameters"));
                }
                ClassElementKind::Set
                    if parameters.len() != 1
                        || parameters[0].starts_with(PARAMETER_REST_MARKER) =>
                {
                    return Err(self.error("a class setter must have exactly one parameter"));
                }
                _ => {}
            }
            let kind = if matches!(kind, ClassElementKind::Get | ClassElementKind::Set) {
                kind
            } else if !is_static
                && matches!(&key, PropertyKey::Static(name) if name.as_str() == "constructor")
            {
                ClassElementKind::Constructor
            } else {
                ClassElementKind::Method
            };
            return Ok(ClassElement {
                key,
                kind,
                is_static,
                is_async,
                is_generator,
                parameters,
                body: body.into(),
                initializer: None,
                offset,
                source: self.source_span(member_start),
            });
        }
        if matches!(kind, ClassElementKind::Get | ClassElementKind::Set) {
            return Err(self.error("expected '(' after accessor name"));
        }
        if is_async || is_generator {
            return Err(self.error("expected '(' after method name"));
        }
        let initializer = if self.take(&TokenKind::Equal) {
            // Class field Initializer[~Yield, ~Await] closes over the outer
            // scope, but does not inherit its yield/await expression grammar.
            // The already-parsed computed property key still uses the outer
            // context, and nested async/generator functions set their own.
            let previous_async = std::mem::replace(&mut self.in_async, false);
            let previous_generator = std::mem::replace(&mut self.in_generator, false);
            let initializer = self.with_super_property(Self::assignment);
            self.in_async = previous_async;
            self.in_generator = previous_generator;
            Some(initializer?)
        } else {
            None
        };
        self.class_field_terminator()?;
        Ok(ClassElement {
            key,
            kind: if kind == ClassElementKind::AutoAccessor {
                kind
            } else {
                ClassElementKind::Field
            },
            is_static,
            is_async: false,
            is_generator: false,
            parameters: Vec::new(),
            body: Arc::default(),
            initializer,
            offset,
            source: self.source_span(member_start),
        })
    }

    /// Field terminator with automatic semicolon insertion: an explicit `;`,
    /// the next element on a new line, or the class body's closing brace.
    fn class_field_terminator(&mut self) -> Result<(), JsError> {
        if self.take(&TokenKind::Semicolon) || self.at(&TokenKind::RightBrace) {
            return Ok(());
        }
        if self.current().after_newline {
            return Ok(());
        }
        Err(self.error("expected ';' after class field"))
    }

    fn class_element_key(&mut self) -> Result<PropertyKey, JsError> {
        if let TokenKind::PrivateName(name) = &self.current().kind {
            let name = name.to_string();
            self.advance();
            return Ok(PropertyKey::Private(name));
        }
        self.property_key()
    }

    /// An untagged template literal: the chunks and the substituted values are
    /// concatenated at parse time, because that is all the value of `` `a${x}` ``
    /// is.
    fn template_literal(
        &mut self,
        parts: Box<[TemplatePart]>,
        offset: usize,
    ) -> Result<Expr, JsError> {
        let mut result = Expr::Literal(JsValue::String((String::new()).into()));
        for part in parts {
            let next = match part {
                TemplatePart::Quasi { cooked, .. } => {
                    Expr::Literal(JsValue::String(cooked.ok_or_else(|| {
                        JsError::syntax("invalid escape in untagged template", offset)
                    })?))
                }
                TemplatePart::Expression(source) => self.template_expression(&source, offset)?,
            };
            result = Expr::Binary {
                offset: self.previous_offset(),
                operator: BinaryOp::TemplateConcat,
                left: Box::new(result),
                right: Box::new(next),
            };
        }
        Ok(result)
    }

    /// ECMA-262 13.3.11 `TaggedTemplate`. The quasis and the substitutions are
    /// kept apart so the runtime can materialise a template object whose indices
    /// are the cooked strings and whose `raw` property is the unprocessed text.
    fn tagged_template(
        &mut self,
        tag: Expr,
        parts: Box<[TemplatePart]>,
        offset: usize,
    ) -> Result<Expr, JsError> {
        let mut quasis = Vec::new();
        let mut expressions = Vec::new();
        for part in parts {
            match part {
                TemplatePart::Quasi { cooked, raw } => quasis.push((cooked, raw)),
                TemplatePart::Expression(source) => {
                    expressions.push(self.template_expression(&source, offset)?);
                }
            }
        }
        Ok(Expr::TaggedTemplate {
            tag: Box::new(tag),
            site: Arc::new(()),
            quasis,
            expressions,
            offset,
        })
    }

    /// A `${...}` substitution, re-lexed from the source the template lexer
    /// captured so it can be parsed as an ordinary expression.
    fn template_expression(&mut self, source: &SourceText, offset: usize) -> Result<Expr, JsError> {
        let limits = RuntimeLimits::default();
        let tokens =
            super::lexer::tokenize_source_text(source, &limits, self.module.is_some(), false)?;
        // The substitution's own text is the source its functions are sliced from.
        let mut parser = Parser::new(Arc::from(source.as_str()), tokens, &limits);
        // The substitution is part of the enclosing function, class and module,
        // so it sees the same `await`/`yield`, private names and `import.meta`.
        parser.in_async = self.in_async;
        parser.in_generator = self.in_generator;
        parser.in_parameters = self.in_parameters;
        parser.strict = self.strict;
        parser
            .private_references
            .clone_from(&self.private_references);
        parser.super_property_allowed = self.super_property_allowed;
        parser.super_call_allowed = self.super_call_allowed;
        parser.new_target_allowed = self.new_target_allowed;
        parser.function_depth = self.function_depth;
        parser.module = self.module.as_ref().map(|_| ModuleInfo::default());
        let expression = parser.expression()?;
        if !parser.at(&TokenKind::Eof) {
            return Err(JsError::syntax(
                "unexpected token in template interpolation",
                offset,
            ));
        }
        // References the substitution made to an enclosing class body belong
        // to that body now.
        self.private_references = parser.private_references;
        Ok(expression)
    }

    fn function_expression(&mut self, is_async: bool, start: usize) -> Result<Expr, JsError> {
        let is_generator = self.take(&TokenKind::Star);
        let kind = FunctionKind::new(is_async, is_generator);
        let name = if let TokenKind::Identifier(name) = &self.current().kind {
            let name = name.to_string();
            self.advance();
            Some(name)
        } else {
            None
        };
        // The name of a function expression takes its own kind's `yield`/`await`
        // restriction (ECMA-262 15.5, 15.6, 15.8).
        if let Some(name) = &name {
            let restricted =
                (kind.is_generator() && name == "yield") || (kind.is_async() && name == "await");
            if restricted {
                return Err(self.error("function expression name is not allowed here"));
            }
        }
        let (parameters, body, strict) = self.function_tail(kind)?;
        // Strict code, including a body with its own directive, refuses a restricted name (ECMA-262 15.2.1).
        if let Some(name) = &name
            && strict
            && is_strict_restricted_binding(name)
        {
            return Err(self.error("function expression name is not allowed in strict code"));
        }
        Ok(Expr::Function {
            offset: self.previous_offset(),
            name,
            parameters: parameters.into_boxed_slice(),
            body: body.into(),
            kind,
            source: Box::new(self.source_span(start)),
            strict,
        })
    }

    /// A class name is strict-mode code even in a sloppy script (ECMA-262
    /// 15.7.1), so the strict reserved words and `arguments`/`eval` are refused.
    fn check_class_name(&self, name: &str) -> Result<(), JsError> {
        if is_strict_reserved_word(name) || name == "arguments" {
            return Err(self.error("class name is reserved in strict mode"));
        }
        // A class name is a BindingIdentifier, so `await` and `yield` follow
        // the same contextual rules as any other binding.
        self.check_contextual_binding(name)
    }

    /// The statements of a class static block. It is a function-like boundary
    /// of its own: no label or loop encloses it, `return` is not allowed, and
    /// `await` and `arguments` are not identifiers (ECMA-262 15.7.1).
    fn static_block_body(&mut self) -> Result<Vec<Statement>, JsError> {
        let previous_labels = std::mem::take(&mut self.labels);
        let previous_switch_depth = std::mem::replace(&mut self.switch_depth, 0);
        let previous_loop_depth = std::mem::replace(&mut self.loop_depth, 0);
        let previous_function_depth = std::mem::replace(&mut self.function_depth, 0);
        let previous_static_block = std::mem::replace(&mut self.static_block, true);
        let previous_static_await = std::mem::replace(&mut self.static_block_await, true);
        let previous_async = std::mem::replace(&mut self.in_async, false);
        let previous_generator = std::mem::replace(&mut self.in_generator, false);
        let result = self.with_super_property(|parser| parser.statement_list(true));
        self.labels = previous_labels;
        self.switch_depth = previous_switch_depth;
        self.loop_depth = previous_loop_depth;
        self.function_depth = previous_function_depth;
        self.static_block = previous_static_block;
        self.static_block_await = previous_static_await;
        self.in_async = previous_async;
        self.in_generator = previous_generator;
        let body = result?;
        validate_declaration_conflicts(&body, true, self.strict)?;
        Ok(body)
    }

    /// Parse a class field initializer or static block: `super.name` and
    /// `new.target` are valid there, and `super()` is not (ECMA-262 15.7.1).
    fn with_super_property<T>(
        &mut self,
        parse: impl FnOnce(&mut Self) -> Result<T, JsError>,
    ) -> Result<T, JsError> {
        let previous_property = std::mem::replace(&mut self.super_property_allowed, true);
        let previous_call = std::mem::replace(&mut self.super_call_allowed, false);
        let previous_new_target = std::mem::replace(&mut self.new_target_allowed, true);
        let result = parse(self);
        self.super_property_allowed = previous_property;
        self.super_call_allowed = previous_call;
        self.new_target_allowed = previous_new_target;
        result
    }

    /// The parameters and body of an ordinary function, which has no `super`.
    fn function_tail(
        &mut self,
        kind: FunctionKind,
    ) -> Result<(Vec<String>, Vec<Statement>, bool), JsError> {
        self.function_tail_with(kind, false, false)
    }

    /// The parameters and body of a method: `super.name` is valid in it, and
    /// `super()` only when `super_call` (a derived class's constructor).
    fn method_tail(
        &mut self,
        kind: FunctionKind,
        super_call: bool,
    ) -> Result<(Vec<String>, Vec<Statement>, bool), JsError> {
        self.function_tail_with(kind, true, super_call)
    }

    fn function_tail_with(
        &mut self,
        kind: FunctionKind,
        super_property: bool,
        super_call: bool,
    ) -> Result<(Vec<String>, Vec<Statement>, bool), JsError> {
        let previous_async = std::mem::replace(&mut self.in_async, kind.is_async());
        let previous_generator = std::mem::replace(&mut self.in_generator, kind.is_generator());
        let previous_parameters = std::mem::replace(&mut self.in_parameters, false);
        let previous_super_property =
            std::mem::replace(&mut self.super_property_allowed, super_property);
        let previous_super_call = std::mem::replace(&mut self.super_call_allowed, false);
        // A function body is a new jump target: no label or loop encloses it.
        let previous_labels = std::mem::take(&mut self.labels);
        let previous_switch_depth = std::mem::replace(&mut self.switch_depth, 0);
        let previous_static_block = std::mem::replace(&mut self.static_block, false);
        let previous_static_await = std::mem::replace(&mut self.static_block_await, false);
        let previous_new_target = std::mem::replace(&mut self.new_target_allowed, true);
        let result = self.function_tail_inner(super_call);
        self.in_async = previous_async;
        self.in_generator = previous_generator;
        self.in_parameters = previous_parameters;
        self.new_target_allowed = previous_new_target;
        self.super_property_allowed = previous_super_property;
        self.super_call_allowed = previous_super_call;
        self.labels = previous_labels;
        self.switch_depth = previous_switch_depth;
        self.static_block = previous_static_block;
        self.static_block_await = previous_static_await;
        let (parameters, mut body, strict) = result?;
        // ECMA-262 15.2.1.1 and 15.4.1.1: a duplicate parameter name is an early
        // error unless the function is sloppy, not a method, and has a simple
        // parameter list. Sloppy duplicates bind left to right, so the last wins.
        if (strict || super_property || !is_simple_parameter_list(&parameters))
            && has_duplicate_parameter(&parameters)
        {
            return Err(self.error("duplicate parameter name is not allowed in this function"));
        }
        validate_declaration_conflicts(&body, true, self.strict)?;
        validate_parameters_against_body(&parameters, &body)?;
        // Parameters of strict code are checked as strict code, including an
        // inherited strictness such as a class body's (ECMA-262 11.2.2, 15.2.1).
        if strict {
            validate_strict_parameters(&parameters)?;
        }
        // A function whose own body is strict is checked as strict code here,
        // whatever the enclosing script is (ECMA-262 11.2.2).
        if has_use_strict_directive(&body) {
            validate_strict_statements(&body)?;
        }
        // Annex B.3.2.1: a sloppy body's block-level functions are marked here, since
        // function code has no runtime condition beyond its parameter names.
        if !strict {
            annex_b::mark_function_body(&mut body, &parameters);
        }
        Ok((parameters, body, strict))
    }

    /// Formal `BindingIdentifier` is distinct from a lexical declaration:
    /// sloppy parameters may use the contextual token `let`. A strict
    /// function body subsequently validates its complete parameter list.
    fn parameter_identifier(&mut self) -> Result<String, JsError> {
        let name = match self.advance().kind {
            TokenKind::Identifier(name) => name.into_owned(),
            TokenKind::Let if !self.strict => "let".to_owned(),
            _ => return Err(self.error("expected a parameter name")),
        };
        self.check_contextual_binding(&name)?;
        Ok(name)
    }

    /// Parse the shared parenthesized parameter grammar of functions, methods
    /// and arrows. Initializers always allow `in`, including in a for-head.
    fn formal_parameters(&mut self) -> Result<FormalParameters, JsError> {
        self.require(
            &TokenKind::LeftParen,
            "expected '(' before function parameters",
        )?;
        let previous_parameters = std::mem::replace(&mut self.in_parameters, true);
        let previous_no_in = std::mem::replace(&mut self.no_in, false);
        let mut parameters = Vec::new();
        let mut markers: Vec<Statement> = Vec::new();
        let mut patterns = Vec::new();
        if !self.at(&TokenKind::RightParen) {
            loop {
                if self.take(&TokenKind::Ellipsis) {
                    // A rest element may destructure: the rest array is bound to an
                    // anonymous slot, which the pattern is lowered from (ECMA-262 15.1.1).
                    if self.at(&TokenKind::LeftBrace) || self.at(&TokenKind::LeftBracket) {
                        let pattern = self.binding_pattern()?;
                        let temporary = format!("\0param_{}", parameters.len());
                        patterns.push((parameters.len(), temporary.clone(), pattern));
                        parameters.push(format!("{PARAMETER_REST_MARKER}{temporary}"));
                        break;
                    }
                    let parameter = self.parameter_identifier()?;
                    parameters.push(format!("{PARAMETER_REST_MARKER}{parameter}"));
                    break;
                }
                // A destructuring parameter binds an anonymous argument slot;
                // the pattern is lowered to a `var` declaration that the call
                // runs for that slot (see `Statement::ParameterPattern`).
                let parameter =
                    if self.at(&TokenKind::LeftBrace) || self.at(&TokenKind::LeftBracket) {
                        let pattern = self.binding_pattern()?;
                        let temporary = format!("\0param_{}", parameters.len());
                        patterns.push((parameters.len(), temporary.clone(), pattern));
                        temporary
                    } else {
                        self.parameter_identifier()?
                    };
                let has_default = self.take(&TokenKind::Equal);
                if has_default {
                    let value = self.assignment()?;
                    markers.push(Statement::ParameterDefault {
                        index: parameters.len(),
                        value,
                        offset: self.previous_offset(),
                    });
                }
                parameters.push(if has_default {
                    format!("{PARAMETER_DEFAULT_MARKER}{parameter}")
                } else {
                    parameter
                });
                if !self.take(&TokenKind::Comma) || self.at(&TokenKind::RightParen) {
                    break;
                }
            }
        }
        // A non-simple list (defaults, rest, or patterns) never allows a duplicate,
        // and its pattern names count too (ECMA-262 15.2.1.1).
        if !is_simple_parameter_list(&parameters) {
            let mut names: Vec<String> = parameters
                .iter()
                .map(|parameter| parameter_binding_name(parameter).to_owned())
                .collect();
            for (_, _, pattern) in &patterns {
                collect_binding_names(pattern, &mut names);
            }
            if has_duplicate_parameter(&names) {
                return Err(self.error("duplicate parameter name is not allowed in this function"));
            }
        }
        self.require(&TokenKind::RightParen, "expected ')' after parameters")?;
        self.in_parameters = previous_parameters;
        self.no_in = previous_no_in;
        Ok(FormalParameters {
            names: parameters,
            patterns,
            markers,
        })
    }

    /// `super_call` is the call permission of the body; parameters never have it.
    fn function_tail_inner(
        &mut self,
        super_call: bool,
    ) -> Result<(Vec<String>, Vec<Statement>, bool), JsError> {
        let dynamic_boundaries = self.dynamic_boundaries.take();
        let FormalParameters {
            names: parameters,
            patterns,
            mut markers,
        } = self.formal_parameters()?;
        if let Some((parameters_end, _)) = dynamic_boundaries
            && self
                .tokens
                .get(self.cursor.saturating_sub(1))
                .map(|token| token.offset)
                != Some(parameters_end)
        {
            return Err(self.error("dynamic function parameter list crosses its boundary"));
        }
        self.super_call_allowed = super_call;
        self.require(&TokenKind::LeftBrace, "expected '{' before function body")?;
        let previous_function_depth = self.function_depth;
        let previous_loop_depth = self.loop_depth;
        let previous_no_in = self.no_in;
        let previous_strict = self.strict;
        let body_strict = previous_strict || self.prologue_is_strict(self.cursor)?;
        self.function_depth = self.function_depth.saturating_add(1);
        self.loop_depth = 0;
        self.no_in = false;
        self.strict = body_strict;
        let body = self.statement_list(true);
        let strict = self.strict;
        self.function_depth = previous_function_depth;
        self.loop_depth = previous_loop_depth;
        self.no_in = previous_no_in;
        self.strict = previous_strict;
        let mut body = body?;
        self.require(&TokenKind::RightBrace, "expected '}' after function body")?;
        if let Some((_, body_end)) = dynamic_boundaries
            && self
                .tokens
                .get(self.cursor.saturating_sub(1))
                .map(|token| token.offset)
                != Some(body_end)
        {
            return Err(self.error("dynamic function body crosses its boundary"));
        }
        // Checked before the lowering below moves the parameter defaults ahead
        // of the body, which would hide the directive prologue.
        if !is_simple_parameter_list(&parameters) && has_use_strict_directive(&body) {
            return Err(self.error("'use strict' is not allowed with non-simple parameters"));
        }
        let offset = self.previous_offset();
        for (index, temporary, pattern) in patterns {
            let mut declarations = Vec::new();
            Self::lower_declarator(pattern, Expr::Identifier(temporary), &mut declarations);
            markers.push(Statement::ParameterPattern {
                index,
                declarations,
                offset,
            });
        }
        if !markers.is_empty() {
            markers.extend(body);
            body = markers;
        }
        Ok((parameters, body, strict))
    }

    fn object_literal(&mut self) -> Result<Expr, JsError> {
        // Member values are `[+In]` even inside a for-loop initializer.
        self.in_allowed(|parser| {
            let mut properties = Vec::new();
            let mut trailing_comma = false;
            let mut seen_prototype_setter = false;
            while !parser.at(&TokenKind::RightBrace) {
                let property = parser.object_member()?;
                // A duplicate prototype setter is an early error for an
                // object literal, but can be a valid destructuring target.
                // Reuse the pattern-only cover resolution instead of deciding
                // before the surrounding assignment or for-of/in is known.
                if is_prototype_setter(&property)
                    && std::mem::replace(&mut seen_prototype_setter, true)
                {
                    parser.pending_covers = parser.pending_covers.saturating_add(1);
                }
                trailing_comma = parser.take(&TokenKind::Comma);
                if properties.is_empty() {
                    properties.reserve_exact(if trailing_comma { 2 } else { 1 });
                }
                properties.push(property);
                if !trailing_comma {
                    break;
                }
            }
            parser.require(&TokenKind::RightBrace, "expected '}' after object literal")?;
            Ok(Expr::Object {
                properties,
                trailing_comma,
            })
        })
    }

    /// One member of an object literal (ECMA-262 13.2.5): a spread, a method,
    /// an accessor, a `PropertyName : AssignmentExpression` pair, or a shorthand
    /// `IdentifierReference`.
    fn object_member(&mut self) -> Result<ObjectProperty, JsError> {
        // A method's text starts at its first modifier or name (ECMA-262 15.4).
        let start = self.current().offset;
        if self.take(&TokenKind::Ellipsis) {
            self.pattern_candidate = true;
            return Ok(ObjectProperty {
                key: PropertyKey::Spread,
                value: self.assignment()?,
                accessor: None,
                shorthand: false,
                method: false,
            });
        }
        // `async` is a method modifier only when a property name follows on
        // the same line (`async [no LineTerminator here] *`). `{ async }`,
        // `{ async: 1 }` and `{ async() {} }` keep it as the name.
        let is_async = matches!(&self.current().kind, TokenKind::Identifier(name) if name == "async")
            && !self.current().escaped
            && self.tokens.get(self.cursor + 1).is_some_and(|next| {
                !next.after_newline
                    && !matches!(
                        next.kind,
                        TokenKind::LeftParen
                            | TokenKind::Colon
                            | TokenKind::Comma
                            | TokenKind::RightBrace
                            | TokenKind::Equal
                    )
            });
        if is_async {
            self.advance();
        }
        let is_generator = self.take(&TokenKind::Star);
        if is_async || is_generator {
            let key = self.property_key()?;
            return self.object_method(key, FunctionKind::new(is_async, is_generator), start);
        }
        // `get` and `set` are accessor keywords only when a property name
        // follows; `{ get }`, `{ get: 1 }`, `{ get() {} }` and `{ get = 1 }`
        // keep them as names.
        let next_kind = self.tokens.get(self.cursor + 1).map(|token| &token.kind);
        let accessor = match &self.current().kind {
            TokenKind::Identifier(name)
                if (name == "get" || name == "set")
                    && !self.current().escaped
                    && !matches!(
                        next_kind,
                        Some(
                            TokenKind::LeftParen
                                | TokenKind::Colon
                                | TokenKind::Comma
                                | TokenKind::RightBrace
                                | TokenKind::Equal
                        )
                    ) =>
            {
                if name == "get" {
                    Some(ObjectAccessorKind::Getter)
                } else {
                    Some(ObjectAccessorKind::Setter)
                }
            }
            _ => None,
        };
        if let Some(accessor) = accessor {
            self.advance();
            let key = self.property_key()?;
            let name = static_key_name(&key);
            let (parameters, body, strict) = self.method_tail(FunctionKind::Normal, false)?;
            // A getter takes no parameters; a setter takes exactly one, which may
            // carry a default but may not be a rest parameter (ECMA-262 15.4.1).
            match accessor {
                ObjectAccessorKind::Getter if !parameters.is_empty() => {
                    return Err(self.error("an object getter must not have parameters"));
                }
                ObjectAccessorKind::Setter
                    if parameters.len() != 1
                        || parameters[0].starts_with(PARAMETER_REST_MARKER) =>
                {
                    return Err(self.error("an object setter must have exactly one parameter"));
                }
                _ => {}
            }
            return Ok(ObjectProperty {
                key,
                value: Expr::Function {
                    offset: self.previous_offset(),
                    name,
                    parameters: parameters.into_boxed_slice(),
                    body: body.into(),
                    kind: FunctionKind::Normal,
                    strict,
                    source: Box::new(self.source_span(start)),
                },
                accessor: Some(accessor),
                shorthand: false,
                method: false,
            });
        }
        // A shorthand member names an IdentifierReference, so a reserved word,
        // a literal or a string cannot stand alone.
        // `let` is lexed as a keyword but is an ordinary name here.
        let shorthand_allowed = match &self.current().kind {
            TokenKind::Identifier(name) => !ALWAYS_RESERVED_NAMES.contains(&name.as_ref()),
            TokenKind::Let => true,
            _ => false,
        };
        let key = self.property_key()?;
        if self.at(&TokenKind::LeftParen) {
            return self.object_method(key, FunctionKind::Normal, start);
        }
        if self.take(&TokenKind::Colon) {
            self.pattern_candidate = true;
            return Ok(ObjectProperty {
                key,
                value: self.assignment()?,
                accessor: None,
                shorthand: false,
                method: false,
            });
        }
        match key {
            PropertyKey::Static(name) if shorthand_allowed => {
                // The shorthand is an IdentifierReference (ECMA-262 13.2.5.1).
                let restricted = (self.in_generator && name.as_str() == "yield")
                    || (self.in_async && name.as_str() == "await")
                    || (self.static_block_await && name.as_str() == "await")
                    || (self.static_block && name.as_str() == "arguments");
                if restricted {
                    return Err(self.error("name is not a valid identifier reference here"));
                }
                if self.take(&TokenKind::Equal) {
                    // `{ name = value }` is a CoverInitializedName: it is an
                    // AssignmentPattern only if the literal becomes a pattern
                    // (ECMA-262 13.2.5.1). `assignment` rejects it otherwise.
                    let default = self.assignment()?;
                    self.pending_covers = self.pending_covers.saturating_add(1);
                    return Ok(ObjectProperty {
                        key: PropertyKey::Static(name.clone()),
                        value: Expr::Assignment {
                            offset: self.previous_offset(),
                            target: Box::new(Expr::Identifier(name.as_str().to_owned())),
                            value: Box::new(default),
                            parenthesized_target: false,
                        },
                        accessor: None,
                        shorthand: true,
                        method: false,
                    });
                }
                Ok(ObjectProperty {
                    key: PropertyKey::Static(name.clone()),
                    value: Expr::Identifier(name.as_str().to_owned()),
                    accessor: None,
                    shorthand: true,
                    method: false,
                })
            }
            PropertyKey::Computed(_) => {
                Err(self.error("expected ':' after computed property name"))
            }
            _ => Err(self.error("expected ':' after property name")),
        }
    }

    /// The parameters and body of an object-literal method whose key has been
    /// read. Only a literal key names the function; a computed key is named at
    /// run time.
    fn object_method(
        &mut self,
        key: PropertyKey,
        kind: FunctionKind,
        start: usize,
    ) -> Result<ObjectProperty, JsError> {
        let name = static_key_name(&key);
        let (parameters, body, strict) = self.method_tail(kind, false)?;
        Ok(ObjectProperty {
            key,
            value: Expr::Function {
                offset: self.previous_offset(),
                name,
                parameters: parameters.into_boxed_slice(),
                body: body.into(),
                kind,
                strict,
                source: Box::new(self.source_span(start)),
            },
            accessor: None,
            shorthand: false,
            method: true,
        })
    }

    fn array_literal(&mut self) -> Result<Expr, JsError> {
        let mut elements = Vec::new();
        let mut trailing_comma = false;
        // Elisions (`[, ,]`) produce holes.
        while !self.at(&TokenKind::RightBracket) && !self.at(&TokenKind::Eof) {
            if self.take(&TokenKind::Comma) {
                elements.push(Expr::Elision);
                continue;
            }
            // An element may be a rest target or an element of an assignment
            // pattern, so a cover-initialized name inside it is not an error yet.
            let spread = self.take(&TokenKind::Ellipsis);
            self.pattern_candidate = true;
            let element = if spread {
                Expr::Spread(Box::new(self.assignment()?))
            } else {
                self.assignment()?
            };
            trailing_comma = self.take(&TokenKind::Comma);
            if elements.is_empty() {
                elements.reserve_exact(if trailing_comma { 2 } else { 1 });
            }
            elements.push(element);
            if !trailing_comma {
                break;
            }
        }
        self.require(&TokenKind::RightBracket, "expected ']' after array literal")?;
        Ok(Expr::Array {
            elements,
            trailing_comma,
        })
    }

    /// ECMA-262 13.2.5 `PropertyName`: a literal name, or `[ AssignmentExpression ]`
    /// whose value is converted to a key at run time.
    fn property_key(&mut self) -> Result<PropertyKey, JsError> {
        if self.take(&TokenKind::LeftBracket) {
            // The bracketed name is `[+In]` even inside a for-loop initializer.
            let key = self.in_allowed(Self::assignment)?;
            self.require(
                &TokenKind::RightBracket,
                "expected ']' after computed property name",
            )?;
            return Ok(PropertyKey::Computed(Box::new(key)));
        }
        Ok(PropertyKey::Static(PropertyNameKey::from(
            self.property_name()?,
        )))
    }

    /// The name after a `.`: an `IdentifierName`, so a string or numeric literal is
    /// not one (ECMA-262 13.3.2).
    fn member_name(&mut self) -> Result<String, JsError> {
        if matches!(
            self.current().kind,
            TokenKind::String(_) | TokenKind::Number(_) | TokenKind::BigInt(_)
        ) {
            return Err(self.error("expected a property name after '.'"));
        }
        self.property_name()
    }

    fn property_name(&mut self) -> Result<String, JsError> {
        let token = self.advance();
        // A numeric or string name with legacy syntax is refused in strict code (ECMA-262 B.1.1, B.1.2).
        if token.legacy_syntax
            && self.strict
            && matches!(token.kind, TokenKind::Number(_) | TokenKind::String(_))
        {
            return Err(JsError::syntax(
                "legacy octal syntax is not allowed in strict code",
                token.offset,
            ));
        }
        match token.kind {
            TokenKind::String(name) => Ok(name.to_key()),
            TokenKind::Identifier(name) => Ok(name.into_owned()),
            TokenKind::EscapedReserved(name) => Ok(name.into_string()),
            // A numeric name is the ToString of its value: `1e21` is "1e+21".
            TokenKind::Number(value) => Ok(number_to_string(value)),
            // A BigInt name is the ToString of its value, which is decimal.
            TokenKind::BigInt(value) => Ok(value.to_string_radix(10)),
            // Keywords are valid property names after `.`.
            TokenKind::Let => Ok("let".to_owned()),
            TokenKind::Const => Ok("const".to_owned()),
            TokenKind::Var => Ok("var".to_owned()),
            TokenKind::Function => Ok("function".to_owned()),
            TokenKind::Return => Ok("return".to_owned()),
            TokenKind::New => Ok("new".to_owned()),
            TokenKind::Throw => Ok("throw".to_owned()),
            TokenKind::Try => Ok("try".to_owned()),
            TokenKind::Catch => Ok("catch".to_owned()),
            TokenKind::Finally => Ok("finally".to_owned()),
            TokenKind::If => Ok("if".to_owned()),
            TokenKind::Else => Ok("else".to_owned()),
            TokenKind::While => Ok("while".to_owned()),
            TokenKind::Do => Ok("do".to_owned()),
            TokenKind::For => Ok("for".to_owned()),
            TokenKind::Break => Ok("break".to_owned()),
            TokenKind::Continue => Ok("continue".to_owned()),
            TokenKind::Delete => Ok("delete".to_owned()),
            TokenKind::Typeof => Ok("typeof".to_owned()),
            TokenKind::Void => Ok("void".to_owned()),
            TokenKind::In => Ok("in".to_owned()),
            TokenKind::Instanceof => Ok("instanceof".to_owned()),
            TokenKind::Switch => Ok("switch".to_owned()),
            TokenKind::Case => Ok("case".to_owned()),
            TokenKind::Default => Ok("default".to_owned()),
            TokenKind::This => Ok("this".to_owned()),
            TokenKind::True => Ok("true".to_owned()),
            TokenKind::False => Ok("false".to_owned()),
            TokenKind::Null => Ok("null".to_owned()),
            _ => Err(JsError::syntax("expected a property name", token.offset)),
        }
    }

    /// Automatic semicolon insertion: accept the statement as terminated
    /// when no explicit separator is present. The recursive-descent
    /// structure ensures each statement consumes exactly its own tokens.
    /// The end of a simple statement. A `;` ends it, and so does a position where
    /// automatic semicolon insertion applies: before `}`, at the end of input, or
    /// after a line break (ECMA-262 12.9.1).
    fn end_statement(&mut self) -> Result<(), JsError> {
        if self.take(&TokenKind::Semicolon)
            || self.at(&TokenKind::RightBrace)
            || self.at(&TokenKind::Eof)
            || self.current().after_newline
        {
            return Ok(());
        }
        Err(self.error("expected ';' after statement"))
    }

    fn require(&mut self, expected: &TokenKind, message: &str) -> Result<(), JsError> {
        if self.take(expected) {
            Ok(())
        } else {
            Err(self.error(message))
        }
    }

    fn take(&mut self, expected: &TokenKind) -> bool {
        if self.at(expected) && !matches!(expected, TokenKind::Eof) {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    fn at(&self, expected: &TokenKind) -> bool {
        std::mem::discriminant(&self.current().kind) == std::mem::discriminant(expected)
    }

    fn advance(&mut self) -> Token<'src> {
        let token = self.current().clone();
        self.previous_offset = token.offset;
        if !matches!(token.kind, TokenKind::Eof) {
            self.cursor = self.cursor.saturating_add(1);
        }
        token
    }

    /// Offset of the most recently consumed token: the best cheap position
    /// for a node constructed after parsing its tokens.
    fn previous_offset(&self) -> usize {
        self.previous_offset
    }

    /// The source text from `start` to the end of the last consumed token. Both
    /// `advance` and `take` move the cursor past the token they consume, so that
    /// token is the one before the cursor, whatever path consumed it.
    fn source_span(&self, start: usize) -> SourceSpan {
        let end = self
            .cursor
            .checked_sub(1)
            .and_then(|index| self.tokens.get(index))
            .map_or(start, |token| token.end);
        SourceSpan {
            text: Arc::clone(&self.source),
            surrogates: self.surrogates.clone(),
            start,
            end,
        }
    }

    fn current(&self) -> &Token<'src> {
        // The lexer appends EOF and neither advance nor take crosses it.
        &self.tokens[self.cursor]
    }

    fn error(&self, message: &str) -> JsError {
        JsError::syntax(message, self.current().offset)
    }
}

/// Whether a token after a line break continues the expression before it, so
/// no automatic semicolon is inserted there (ECMA-262 12.9.1).
fn continues_expression(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::LeftParen
            | TokenKind::LeftBracket
            | TokenKind::Dot
            | TokenKind::QuestionDot
            | TokenKind::Question
            | TokenKind::QuestionQuestion
            | TokenKind::Template(_)
            | TokenKind::Comma
            | TokenKind::Equal
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::StarStar
            | TokenKind::Slash
            | TokenKind::Percent
            | TokenKind::Less
            | TokenKind::LessEqual
            | TokenKind::Greater
            | TokenKind::GreaterEqual
            | TokenKind::LeftShift
            | TokenKind::RightShift
            | TokenKind::UnsignedRightShift
            | TokenKind::EqualEqual
            | TokenKind::EqualEqualEqual
            | TokenKind::BangEqual
            | TokenKind::BangEqualEqual
            | TokenKind::Ampersand
            | TokenKind::Pipe
            | TokenKind::Caret
            | TokenKind::AndAnd
            | TokenKind::OrOr
            | TokenKind::In
            | TokenKind::Instanceof
    )
}

/// Whether `statement` is a declaration rather than a `Statement` (ECMA-262
/// 14.1, 14.11): a function, class, or `let`/`const` declaration, possibly
/// labelled.
fn is_declaration(statement: &Statement) -> bool {
    match statement {
        Statement::Function { .. } | Statement::Class { .. } => true,
        Statement::Variable { kind, .. } | Statement::VariableList { kind, .. } => {
            *kind != VariableKind::Var
        }
        Statement::Labeled { body, .. } => is_declaration(body),
        _ => false,
    }
}

fn has_use_strict_directive(statements: &[Statement]) -> bool {
    statements
        .iter()
        .take_while(|statement| {
            matches!(
                statement,
                Statement::Expression(Expr::Literal(JsValue::String(_)))
            )
        })
        .any(|statement| {
            matches!(
                statement,
                Statement::Expression(Expr::Literal(JsValue::String(value))) if value == "use strict"
            )
        })
}

fn is_identifier_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|character| character.is_alphabetic() || matches!(character, '_' | '$'))
        && characters.all(|character| {
            character.is_alphanumeric() || matches!(character, '_' | '$' | '\u{200c}' | '\u{200d}')
        })
        && !matches!(
            name,
            "let"
                | "const"
                | "var"
                | "function"
                | "return"
                | "new"
                | "throw"
                | "try"
                | "catch"
                | "finally"
                | "if"
                | "else"
                | "while"
                | "do"
                | "for"
                | "break"
                | "continue"
                | "delete"
                | "typeof"
                | "void"
                | "in"
                | "instanceof"
                | "switch"
                | "case"
                | "default"
                | "this"
                | "true"
                | "false"
                | "null"
                | "undefined"
        )
}

fn validate_strict_statements(statements: &[Statement]) -> Result<(), JsError> {
    for statement in statements {
        validate_strict_statement(statement)?;
    }
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "one arm per statement kind keeps the strict-mode rules explicit"
)]
fn validate_strict_statement(statement: &Statement) -> Result<(), JsError> {
    match statement {
        Statement::Variable {
            kind: VariableKind::Var,
            name,
            ..
        } if is_strict_reserved_word(name) => Err(JsError::syntax(
            format!("{name} is reserved in strict mode"),
            0,
        )),
        Statement::Variable { name, .. } if is_strict_restricted_binding(name) => {
            validate_strict_binding_names([name.clone()])
        }
        // Reached only from strict code, so the body is strict whatever its own
        // directive says.
        Statement::Function {
            name,
            parameters,
            body,
            ..
        } => {
            if is_strict_restricted_binding(name) {
                return Err(JsError::syntax(
                    format!("{name} is reserved in strict mode"),
                    0,
                ));
            }
            validate_strict_parameters(parameters)?;
            validate_strict_statements(body)
        }
        Statement::Block(statements) => validate_strict_statements(statements),
        Statement::If {
            consequent,
            alternate,
            ..
        } => {
            validate_strict_statement(consequent)?;
            if let Some(alternate) = alternate {
                validate_strict_statement(alternate)?;
            }
            Ok(())
        }
        Statement::While { body, .. } | Statement::For { body, .. } => {
            validate_strict_statement(body)
        }
        Statement::With { object, body, .. } => {
            validate_strict_expression(object)?;
            validate_strict_statement(body)
        }
        Statement::DoWhile {
            condition, body, ..
        } => {
            validate_strict_expression(condition)?;
            validate_strict_statement(body)
        }
        Statement::Labeled { body, .. } => validate_strict_statement(body),
        Statement::ForIn {
            name,
            iterable,
            head_assignment,
            body,
            ..
        } => {
            if is_strict_restricted_binding(name) {
                return Err(JsError::syntax(
                    format!("{name} is reserved in strict mode"),
                    0,
                ));
            }
            if let Some(assignment) = head_assignment {
                validate_strict_expression(assignment)?;
            }
            validate_strict_expression(iterable)?;
            validate_strict_statement(body)
        }
        Statement::ForOf {
            name,
            iterable,
            head_assignment,
            body,
            ..
        } => {
            if is_strict_restricted_binding(name) {
                return Err(JsError::syntax(
                    format!("{name} is reserved in strict mode"),
                    0,
                ));
            }
            if let Some(assignment) = head_assignment {
                validate_strict_expression(assignment)?;
            }
            validate_strict_expression(iterable)?;
            validate_strict_statement(body)
        }
        Statement::ForInExpr {
            target,
            iterable,
            body,
            ..
        } => {
            if matches!(target, Expr::Call { .. }) {
                return Err(JsError::syntax(
                    "call expression is not a strict for-in target",
                    0,
                ));
            }
            validate_strict_expression(target)?;
            validate_strict_expression(iterable)?;
            validate_strict_statement(body)
        }
        Statement::Switch {
            expression, cases, ..
        } => {
            validate_strict_expression(expression)?;
            for (tests, statements) in cases {
                for test in tests {
                    validate_strict_expression(test)?;
                }
                validate_strict_statements(statements)?;
            }
            Ok(())
        }
        Statement::Try {
            body,
            catch,
            finally,
            ..
        } => {
            validate_strict_statements(body)?;
            if let Some(catch) = catch {
                if let Some(parameter) = &catch.parameter {
                    validate_strict_binding_names(parameter.names())?;
                }
                validate_strict_statements(&catch.body)?;
            }
            if let Some(finally) = finally {
                validate_strict_statements(finally)?;
            }
            Ok(())
        }
        Statement::Expression(expression) => validate_strict_expression(expression),
        Statement::Class {
            name,
            super_class,
            elements,
            ..
        } => {
            if is_strict_reserved_word(name) {
                return Err(JsError::syntax(
                    format!("{name} is reserved in strict mode"),
                    0,
                ));
            }
            validate_strict_class(super_class.as_deref(), elements)
        }
        Statement::Variable { value, .. } => {
            value.as_ref().map_or(Ok(()), validate_strict_expression)
        }
        Statement::VariableList { declarations, .. }
        | Statement::ParameterPattern { declarations, .. } => {
            validate_strict_binding_names(
                declarations.iter().flat_map(|(target, _)| target.names()),
            )?;
            declarations
                .iter()
                .filter_map(|(_, value)| value.as_ref())
                .try_for_each(validate_strict_expression)
        }
        Statement::Return(value) => value.as_ref().map_or(Ok(()), validate_strict_expression),
        Statement::Throw(value) => validate_strict_expression(value),
        Statement::ParameterDefault { value, .. } => validate_strict_expression(value),
        Statement::Break(_) | Statement::Continue(_) => Ok(()),
    }
}

fn validate_strict_expression(expression: &Expr) -> Result<(), JsError> {
    match expression {
        Expr::Assignment { target, value, .. }
        | Expr::CompoundAssignment { target, value, .. }
        | Expr::LogicalAssignment { target, value, .. } => {
            if matches!(target.as_ref(), Expr::Call { .. }) {
                return Err(JsError::syntax(
                    "call expression is not a strict assignment target",
                    0,
                ));
            }
            if matches!(target.as_ref(), Expr::Identifier(name) if is_strict_reserved_word(name)) {
                return Err(JsError::syntax(
                    "assignment to a strict mode reserved word",
                    0,
                ));
            }
            validate_strict_expression(target)?;
            validate_strict_expression(value)
        }
        Expr::Function {
            parameters, body, ..
        }
        | Expr::Arrow {
            parameters, body, ..
        } => {
            validate_strict_parameters(parameters)?;
            validate_strict_statements(body)
        }
        Expr::Object { properties, .. } => properties.iter().try_for_each(|property| {
            if let PropertyKey::Computed(key) = &property.key {
                validate_strict_expression(key)?;
            }
            validate_strict_expression(&property.value)
        }),
        Expr::Array { elements, .. } => elements.iter().try_for_each(validate_strict_expression),
        Expr::Spread(expression)
        | Expr::OptionalChain(expression)
        | Expr::OptionalGuard(expression)
        | Expr::Await(expression) => validate_strict_expression(expression),
        Expr::Yield { argument, .. } => argument
            .as_deref()
            .map_or(Ok(()), validate_strict_expression),

        Expr::Unary {
            operator: UnaryOp::Delete,
            operand,
            ..
        } if matches!(operand.as_ref(), Expr::Identifier(_)) => Err(JsError::syntax(
            "delete of an unqualified identifier is not allowed in strict mode",
            0,
        )),
        Expr::Unary { operand, .. } => validate_strict_expression(operand),
        Expr::Binary { left, right, .. } => {
            validate_strict_expression(left)?;
            validate_strict_expression(right)
        }
        Expr::Conditional {
            condition,
            consequent,
            alternate,
            ..
        } => {
            validate_strict_expression(condition)?;
            validate_strict_expression(consequent)?;
            validate_strict_expression(alternate)
        }
        Expr::Update { target, .. } => {
            if matches!(target.as_ref(), Expr::Call { .. }) {
                return Err(JsError::syntax(
                    "call expression is not a strict update target",
                    0,
                ));
            }
            if matches!(target.as_ref(), Expr::Identifier(name) if is_strict_reserved_word(name)) {
                return Err(JsError::syntax("update of a strict mode reserved word", 0));
            }
            validate_strict_expression(target)
        }
        Expr::Member { object, .. } => validate_strict_expression(object),
        Expr::ComputedMember {
            object, property, ..
        } => {
            validate_strict_expression(object)?;
            validate_strict_expression(property)
        }
        Expr::New {
            constructor,
            arguments,
            ..
        }
        | Expr::Call {
            callee: constructor,
            arguments,
            ..
        } => {
            validate_strict_expression(constructor)?;
            arguments.iter().try_for_each(validate_strict_expression)
        }
        Expr::TaggedTemplate {
            tag, expressions, ..
        } => {
            validate_strict_expression(tag)?;
            expressions.iter().try_for_each(validate_strict_expression)
        }
        // `eval` and `arguments` are ordinary references in strict code; the
        // other strict reserved words are not identifiers there.
        Expr::Identifier(name) if name != "eval" && is_strict_reserved_word(name) => Err(
            JsError::syntax(format!("{name} is reserved in strict mode"), 0),
        ),
        Expr::Literal(_)
        | Expr::Elision
        | Expr::RegexLiteral { .. }
        | Expr::This
        | Expr::Identifier(_) => Ok(()),
        Expr::Sequence(expressions) => expressions.iter().try_for_each(validate_strict_expression),
        Expr::Class {
            name,
            super_class,
            elements,
            ..
        } => {
            if name.as_deref().is_some_and(is_strict_reserved_word) {
                return Err(JsError::syntax("class name is reserved in strict mode", 0));
            }
            validate_strict_class(super_class.as_deref(), elements)
        }
        Expr::SuperMember { .. } | Expr::NewTarget => Ok(()),
        Expr::SuperComputedMember { property, .. } => validate_strict_expression(property),
        Expr::SuperCall { arguments, .. } => {
            arguments.iter().try_for_each(validate_strict_expression)
        }
        Expr::PrivateMember { object, .. } | Expr::PrivateIn { object, .. } => {
            validate_strict_expression(object)
        }
    }
}

/// Class bodies are always strict code, so every element body and initializer
/// is validated regardless of a `"use strict"` directive.
fn validate_strict_class(
    super_class: Option<&Expr>,
    elements: &[ClassElement],
) -> Result<(), JsError> {
    if let Some(super_class) = super_class {
        validate_strict_expression(super_class)?;
    }
    for element in elements {
        if let PropertyKey::Computed(key) = &element.key {
            validate_strict_expression(key)?;
        }
        if let Some(initializer) = &element.initializer {
            validate_strict_expression(initializer)?;
            // The field's own grammar is [~Await, ~Yield]. A Script's
            // outer `await` identifier is valid here; Module and strict
            // restrictions are enforced by their own parser/validator.
            validate_reserved_expression(initializer, ReservedContext::default())?;
        }
        if element
            .parameters
            .iter()
            .any(|name| is_strict_reserved_word(name))
        {
            return Err(JsError::syntax(
                "strict mode parameter uses a reserved word",
                0,
            ));
        }
        let context = ReservedContext {
            async_context: element.is_async,
            generator_context: element.is_generator,
        };
        for statement in element.body.iter() {
            validate_reserved_statement(statement, context)?;
        }
        validate_strict_statements(&element.body)?;
    }
    Ok(())
}

/// Whether an async or generator context reserves the given identifier.
#[derive(Clone, Copy, Default)]
struct ReservedContext {
    async_context: bool,
    generator_context: bool,
}

/// `{ name = value }` (`CoverInitializedName`, ECMA-262 13.2.5.1): a shorthand
/// member whose value is the assignment `name = value`. Only a pattern may
/// hold one, so it is an error anywhere an expression is meant.
fn is_cover_initialized(property: &ObjectProperty) -> bool {
    property.shorthand && matches!(property.value, Expr::Assignment { .. })
}

/// Only the static colon form is a prototype setter (ECMA-262 Annex B.3.1).
/// Computed keys, methods, accessors and shorthand remain ordinary properties.
fn is_prototype_setter(property: &ObjectProperty) -> bool {
    matches!(&property.key, PropertyKey::Static(key) if key.as_str() == "__proto__")
        && property.accessor.is_none()
        && !property.shorthand
        && !property.method
}

/// The number of still-unresolved pattern-only members (cover initializers
/// and duplicate prototype setters) that `expression` holds in pattern
/// positions, reached through array elements, spreads and object values. An assignment is opaque: its own `=` already resolved the
/// members in its target. A member anywhere else (a call argument, a member
/// object) is not counted, so the caller reports it.
fn pattern_cover_count(expression: &Expr) -> usize {
    match expression {
        Expr::Array { elements, .. } => elements.iter().map(pattern_cover_count).sum(),
        Expr::Spread(rest) => pattern_cover_count(rest),
        Expr::Object { properties, .. } => {
            let mut seen_prototype_setter = false;
            properties
                .iter()
                .map(|property| {
                    let duplicate = is_prototype_setter(property)
                        && std::mem::replace(&mut seen_prototype_setter, true);
                    usize::from(duplicate)
                        + usize::from(is_cover_initialized(property))
                        + pattern_cover_count(&property.value)
                })
                .sum()
        }
        _ => 0,
    }
}

/// A simple assignment target: a name or a property reference (ECMA-262 13.15.1).
fn is_simple_target(expression: &Expr) -> bool {
    matches!(
        expression,
        Expr::Identifier(_)
            | Expr::Member { .. }
            | Expr::ComputedMember { .. }
            | Expr::PrivateMember { .. }
            | Expr::SuperMember { .. }
            | Expr::SuperComputedMember { .. }
    )
}

/// Whether a parameter list is a `SimpleParameterList` (ECMA-262 15.1.1): plain
/// names only, with no default, rest, or destructuring parameter. Destructuring
/// parameters are recorded under the `\0`-prefixed temporaries of the lowering.
/// Whether two parameters bind the same name.
fn has_duplicate_parameter(parameters: &[String]) -> bool {
    if parameters.len() < 2 {
        return false;
    }
    let mut seen = BTreeSet::new();
    parameters
        .iter()
        .any(|parameter| !seen.insert(parameter_binding_name(parameter)))
}

fn is_simple_parameter_list(parameters: &[String]) -> bool {
    parameters.iter().all(|parameter| {
        !parameter.starts_with(PARAMETER_DEFAULT_MARKER)
            && !parameter.starts_with(PARAMETER_REST_MARKER)
            && !parameter.starts_with('\0')
    })
}

/// Whether strict code refuses `name` as a binding: a strict reserved word, or
/// `eval` or `arguments` (ECMA-262 13.1.1, 15.2.1).
fn is_strict_restricted_binding(name: &str) -> bool {
    is_strict_reserved_word(name) || name == "eval" || name == "arguments"
}

/// Refuse each strictly restricted name among the bindings of a declaration.
fn validate_strict_binding_names(names: impl IntoIterator<Item = String>) -> Result<(), JsError> {
    for name in names {
        if is_strict_restricted_binding(&name) {
            return Err(JsError::syntax(
                format!("{name} cannot be a binding name in strict code"),
                0,
            ));
        }
    }
    Ok(())
}

/// Parameter names in strict code may be neither `eval`, `arguments`, nor a
/// strict reserved word (ECMA-262 15.2.1).
fn validate_strict_parameters(parameters: &[String]) -> Result<(), JsError> {
    for parameter in parameters {
        let name = parameter_binding_name(parameter);
        if is_strict_restricted_binding(name) {
            return Err(JsError::syntax(
                "strict mode parameter uses a reserved word",
                0,
            ));
        }
    }
    Ok(())
}

/// Strip a parameter's default/rest marker to recover its binding name.
pub(crate) fn parameter_binding_name(parameter: &str) -> &str {
    parameter
        .strip_prefix(PARAMETER_DEFAULT_MARKER)
        .or_else(|| parameter.strip_prefix(PARAMETER_REST_MARKER))
        .unwrap_or(parameter)
}

fn check_reserved_identifier(name: &str, context: ReservedContext) -> Result<(), JsError> {
    if context.async_context && name == "await" {
        return Err(JsError::syntax(
            "'await' is not allowed in this async context",
            0,
        ));
    }
    if context.generator_context && name == "yield" {
        return Err(JsError::syntax(
            "'yield' is not allowed as an identifier in a generator",
            0,
        ));
    }
    Ok(())
}

fn validate_reserved_parameters(
    parameters: &[String],
    context: ReservedContext,
) -> Result<(), JsError> {
    for parameter in parameters {
        check_reserved_identifier(parameter_binding_name(parameter), context)?;
    }
    Ok(())
}

fn validate_reserved_statements(
    statements: &[Statement],
    context: ReservedContext,
) -> Result<(), JsError> {
    for statement in statements {
        validate_reserved_statement(statement, context)?;
    }
    Ok(())
}

/// Validate a nested class's elements against async/generator reservations.
fn validate_reserved_class(elements: &[ClassElement]) -> Result<(), JsError> {
    for element in elements {
        if let PropertyKey::Computed(key) = &element.key {
            validate_reserved_expression(key, ReservedContext::default())?;
        }
        if let Some(initializer) = &element.initializer {
            validate_reserved_expression(initializer, ReservedContext::default())?;
        }
        let context = ReservedContext {
            async_context: element.is_async,
            generator_context: element.is_generator,
        };
        for statement in element.body.iter() {
            validate_reserved_statement(statement, context)?;
        }
    }
    Ok(())
}

fn validate_reserved_statement(
    statement: &Statement,
    context: ReservedContext,
) -> Result<(), JsError> {
    match statement {
        Statement::Variable { name, value, .. } => {
            check_reserved_identifier(name, context)?;
            if let Some(value) = value {
                validate_reserved_expression(value, context)?;
            }
        }
        Statement::VariableList { declarations, .. }
        | Statement::ParameterPattern { declarations, .. } => {
            for (target, value) in declarations {
                if let BindingTarget::Name(name) = target {
                    check_reserved_identifier(name, context)?;
                }
                if let Some(value) = value {
                    validate_reserved_expression(value, context)?;
                }
            }
        }
        Statement::Function {
            name,
            parameters,
            body,
            ..
        } => {
            check_reserved_identifier(name, context)?;
            validate_reserved_parameters(parameters, context)?;
            validate_reserved_statements(body, ReservedContext::default())?;
        }
        Statement::Class {
            name,
            super_class,
            elements,
            ..
        } => {
            check_reserved_identifier(name, context)?;
            if let Some(super_class) = super_class {
                validate_reserved_expression(super_class, context)?;
            }
            validate_reserved_class(elements)?;
        }
        Statement::Return(value) => {
            if let Some(value) = value {
                validate_reserved_expression(value, context)?;
            }
        }
        Statement::Throw(value) | Statement::Expression(value) => {
            validate_reserved_expression(value, context)?;
        }
        Statement::If {
            condition,
            consequent,
            alternate,
            ..
        } => {
            validate_reserved_expression(condition, context)?;
            validate_reserved_statement(consequent, context)?;
            if let Some(alternate) = alternate {
                validate_reserved_statement(alternate, context)?;
            }
        }
        Statement::Switch {
            expression, cases, ..
        } => {
            validate_reserved_expression(expression, context)?;
            for (tests, statements) in cases {
                for test in tests {
                    validate_reserved_expression(test, context)?;
                }
                validate_reserved_statements(statements, context)?;
            }
        }
        Statement::With { object, body, .. } => {
            validate_reserved_expression(object, context)?;
            validate_reserved_statement(body, context)?;
        }
        Statement::While {
            condition, body, ..
        } => {
            validate_reserved_expression(condition, context)?;
            validate_reserved_statement(body, context)?;
        }
        Statement::DoWhile {
            condition, body, ..
        } => {
            validate_reserved_expression(condition, context)?;
            validate_reserved_statement(body, context)?;
        }
        Statement::For {
            initializer,
            condition,
            update,
            body,
            ..
        } => {
            if let Some(initializer) = initializer {
                validate_reserved_statement(initializer, context)?;
            }
            if let Some(condition) = condition {
                validate_reserved_expression(condition, context)?;
            }
            if let Some(update) = update {
                validate_reserved_expression(update, context)?;
            }
            validate_reserved_statement(body, context)?;
        }
        Statement::ForIn {
            name,
            iterable,
            head_assignment,
            body,
            ..
        }
        | Statement::ForOf {
            name,
            iterable,
            head_assignment,
            body,
            ..
        } => {
            check_reserved_identifier(name, context)?;
            if let Some(assignment) = head_assignment {
                validate_reserved_expression(assignment, context)?;
            }
            validate_reserved_expression(iterable, context)?;
            validate_reserved_statement(body, context)?;
        }
        Statement::ForInExpr {
            target,
            iterable,
            body,
            ..
        } => {
            validate_reserved_expression(target, context)?;
            validate_reserved_expression(iterable, context)?;
            validate_reserved_statement(body, context)?;
        }
        Statement::Labeled { label, body, .. } => {
            check_reserved_identifier(label, context)?;
            validate_reserved_statement(body, context)?;
        }
        Statement::Try {
            body,
            catch,
            finally,
            ..
        } => {
            validate_reserved_statements(body, context)?;
            if let Some(catch) = catch {
                if let Some(parameter) = &catch.parameter {
                    for name in parameter.names() {
                        check_reserved_identifier(&name, context)?;
                    }
                }
                validate_reserved_statements(&catch.body, context)?;
            }
            if let Some(finally) = finally {
                validate_reserved_statements(finally, context)?;
            }
        }
        Statement::Block(statements) => validate_reserved_statements(statements, context)?,
        Statement::ParameterDefault { value, .. } => {
            validate_reserved_expression(value, context)?;
        }
        Statement::Break(_) | Statement::Continue(_) => {}
    }
    Ok(())
}

fn validate_reserved_expression(
    expression: &Expr,
    context: ReservedContext,
) -> Result<(), JsError> {
    match expression {
        Expr::Identifier(name) => check_reserved_identifier(name, context)?,
        Expr::Elision => {}
        // A function expression's `yield`/`await` restrictions come from its own
        // kind, not the enclosing one. The `name` of a method is a property name
        // and is not checked here.
        Expr::Function {
            parameters,
            body,
            kind,
            ..
        } => {
            let own = ReservedContext {
                async_context: kind.is_async(),
                generator_context: kind.is_generator(),
            };
            validate_reserved_parameters(parameters, own)?;
            validate_reserved_statements(body, ReservedContext::default())?;
        }
        Expr::Arrow {
            parameters, body, ..
        } => {
            validate_reserved_parameters(parameters, context)?;
            validate_reserved_statements(body, ReservedContext::default())?;
        }
        Expr::Class {
            name,
            super_class,
            elements,
            ..
        } => {
            if let Some(name) = name {
                check_reserved_identifier(name, context)?;
            }
            if let Some(super_class) = super_class {
                validate_reserved_expression(super_class, context)?;
            }
            validate_reserved_class(elements)?;
        }
        Expr::Object { properties, .. } => {
            for property in properties {
                if let PropertyKey::Computed(key) = &property.key {
                    validate_reserved_expression(key, context)?;
                }
                validate_reserved_expression(&property.value, context)?;
            }
        }
        Expr::Array { elements, .. } => {
            for element in elements {
                validate_reserved_expression(element, context)?;
            }
        }
        Expr::Spread(inner)
        | Expr::OptionalChain(inner)
        | Expr::OptionalGuard(inner)
        | Expr::Await(inner) => {
            validate_reserved_expression(inner, context)?;
        }
        Expr::Yield { argument, .. } => {
            if let Some(argument) = argument {
                validate_reserved_expression(argument, context)?;
            }
        }
        Expr::Unary { operand, .. } => validate_reserved_expression(operand, context)?,
        Expr::Binary { left, right, .. } => {
            validate_reserved_expression(left, context)?;
            validate_reserved_expression(right, context)?;
        }
        Expr::Conditional {
            condition,
            consequent,
            alternate,
            ..
        } => {
            validate_reserved_expression(condition, context)?;
            validate_reserved_expression(consequent, context)?;
            validate_reserved_expression(alternate, context)?;
        }
        Expr::Update { target, .. } => validate_reserved_expression(target, context)?,
        Expr::Member { object, .. } => validate_reserved_expression(object, context)?,
        Expr::ComputedMember {
            object, property, ..
        } => {
            validate_reserved_expression(object, context)?;
            validate_reserved_expression(property, context)?;
        }
        Expr::New {
            constructor,
            arguments,
            ..
        }
        | Expr::Call {
            callee: constructor,
            arguments,
            ..
        } => {
            validate_reserved_expression(constructor, context)?;
            for argument in arguments {
                validate_reserved_expression(argument, context)?;
            }
        }
        Expr::TaggedTemplate {
            tag, expressions, ..
        } => {
            validate_reserved_expression(tag, context)?;
            for expression in expressions {
                validate_reserved_expression(expression, context)?;
            }
        }
        Expr::Assignment { target, value, .. }
        | Expr::CompoundAssignment { target, value, .. }
        | Expr::LogicalAssignment { target, value, .. } => {
            validate_reserved_expression(target, context)?;
            validate_reserved_expression(value, context)?;
        }
        Expr::Sequence(expressions) => {
            for expression in expressions {
                validate_reserved_expression(expression, context)?;
            }
        }
        Expr::SuperComputedMember { property, .. } => {
            validate_reserved_expression(property, context)?;
        }
        Expr::SuperCall { arguments, .. } => {
            for argument in arguments {
                validate_reserved_expression(argument, context)?;
            }
        }
        Expr::PrivateMember { object, .. } | Expr::PrivateIn { object, .. } => {
            validate_reserved_expression(object, context)?;
        }
        Expr::Literal(_)
        | Expr::RegexLiteral { .. }
        | Expr::This
        | Expr::SuperMember { .. }
        | Expr::NewTarget => {}
    }
    Ok(())
}

fn is_strict_reserved_word(name: &str) -> bool {
    matches!(
        name,
        "implements"
            | "interface"
            | "let"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "static"
            | "yield"
    ) || name == "eval"
}

pub(super) fn collect_var_names(statement: &Statement, names: &mut BTreeSet<String>) {
    match statement {
        Statement::Variable {
            kind: VariableKind::Var,
            name,
            ..
        } => {
            names.insert(name.clone());
        }
        Statement::VariableList {
            kind: VariableKind::Var,
            declarations,
            ..
        }
        | Statement::ParameterPattern { declarations, .. } => {
            for (target, _) in declarations {
                names.extend(target.names());
            }
        }
        Statement::If {
            consequent,
            alternate,
            ..
        } => {
            collect_var_names(consequent, names);
            if let Some(alternate) = alternate {
                collect_var_names(alternate, names);
            }
        }
        Statement::Switch { cases, .. } => {
            for (_, statements) in cases {
                for statement in statements {
                    collect_var_names(statement, names);
                }
            }
        }
        Statement::While { body, .. }
        | Statement::With { body, .. }
        | Statement::Labeled { body, .. }
        | Statement::ForInExpr { body, .. }
        | Statement::DoWhile { body, .. } => collect_var_names(body, names),
        Statement::For {
            initializer, body, ..
        } => {
            if let Some(initializer) = initializer {
                collect_var_names(initializer, names);
            }
            collect_var_names(body, names);
        }
        Statement::ForIn {
            kind, name, body, ..
        } => {
            if *kind == VariableKind::Var {
                names.insert(name.clone());
            }
            collect_var_names(body, names);
        }
        Statement::ForOf {
            kind, name, body, ..
        } => {
            if *kind == VariableKind::Var {
                names.insert(name.clone());
            }
            collect_var_names(body, names);
        }
        Statement::Block(statements) => {
            for statement in statements {
                collect_var_names(statement, names);
            }
        }
        Statement::Try {
            body,
            catch,
            finally,
            ..
        } => {
            for statement in body {
                collect_var_names(statement, names);
            }
            if let Some(catch) = catch {
                for statement in &catch.body {
                    collect_var_names(statement, names);
                }
            }
            if let Some(finally) = finally {
                for statement in finally {
                    collect_var_names(statement, names);
                }
            }
        }
        Statement::Function { .. }
        | Statement::Class { .. }
        | Statement::Variable { .. }
        | Statement::VariableList { .. }
        | Statement::ParameterDefault { .. }
        | Statement::Return(_)
        | Statement::Throw(_)
        | Statement::Break(_)
        | Statement::Continue(_)
        | Statement::Expression(_) => {}
    }
}

/// A catch block's lexical declarations, functions included, may not repeat a
/// name bound by the catch parameter (ECMA-262 14.15.1). Annex B.3.4 relaxes
/// only `var` declarations.
fn validate_catch_body(parameter_names: &[String], body: &[Statement]) -> Result<(), JsError> {
    for statement in body {
        let declared: Vec<String> = match statement {
            Statement::Variable { kind, name, .. } if *kind != VariableKind::Var => {
                vec![name.clone()]
            }
            Statement::VariableList {
                kind, declarations, ..
            } if *kind != VariableKind::Var => declarations
                .iter()
                .flat_map(|(target, _)| target.names())
                .collect(),
            Statement::Class { name, .. } | Statement::Function { name, .. } => vec![name.clone()],
            _ => continue,
        };
        if let Some(name) = declared.iter().find(|name| parameter_names.contains(name)) {
            return Err(JsError::syntax(
                format!("binding {name:?} conflicts with a catch parameter"),
                0,
            ));
        }
    }
    Ok(())
}

/// A function body's lexical declarations may not repeat a parameter name
/// (ECMA-262 15.2.1, 15.3.1, 15.5.1 and their async and generator forms).
/// Destructured parameters are checked by `validate_declaration_conflicts`,
/// which sees their lowered `var` declarations in the body.
fn validate_parameters_against_body(
    parameters: &[String],
    body: &[Statement],
) -> Result<(), JsError> {
    for statement in body {
        let declared: Vec<String> = match statement {
            Statement::Variable { kind, name, .. } if *kind != VariableKind::Var => {
                vec![name.clone()]
            }
            Statement::VariableList {
                kind, declarations, ..
            } if *kind != VariableKind::Var => declarations
                .iter()
                .flat_map(|(target, _)| target.names())
                .collect(),
            Statement::Class { name, .. } => vec![name.clone()],
            _ => continue,
        };
        if let Some(name) = declared.iter().find(|name| {
            parameters
                .iter()
                .any(|parameter| parameter_binding_name(parameter) == name.as_str())
        }) {
            return Err(JsError::syntax(
                format!("binding {name:?} conflicts with a parameter"),
                0,
            ));
        }
    }
    Ok(())
}

/// Module-level name early errors (ECMA-262 16.2.1.1, 16.2.3.1). An imported
/// binding is strict-mode code's binding: it must be a valid strict name and be
/// bound once, and it may not be declared again by the module. Each local export
/// must name a binding the module declares, and each exported name is exported once.
fn validate_module_names(statements: &[Statement], info: &ModuleInfo) -> Result<(), JsError> {
    let mut declared = BTreeSet::new();
    for statement in statements {
        match statement {
            Statement::Variable { kind, name, .. } if *kind != VariableKind::Var => {
                declared.insert(name.clone());
            }
            Statement::VariableList {
                kind, declarations, ..
            } if *kind != VariableKind::Var => {
                for (target, _) in declarations {
                    declared.extend(target.names());
                }
            }
            Statement::Class { name, .. } | Statement::Function { name, .. } => {
                declared.insert(name.clone());
            }
            _ => {}
        }
        collect_var_names(statement, &mut declared);
    }
    let mut imported = BTreeSet::new();
    for entry in &info.imports {
        validate_strict_binding_names([entry.local.clone()])?;
        if !imported.insert(entry.local.clone()) || declared.contains(&entry.local) {
            return Err(JsError::syntax(
                format!("binding {:?} is declared more than once", entry.local),
                0,
            ));
        }
    }
    for (_, local) in &info.local_exports {
        if local != DEFAULT_BINDING && !declared.contains(local) && !imported.contains(local) {
            return Err(JsError::syntax(
                format!("export of {local:?}, which the module does not declare"),
                0,
            ));
        }
    }
    let mut exported = BTreeSet::new();
    let names = info
        .local_exports
        .iter()
        .map(|(exported, _)| exported)
        .chain(info.indirect_exports.iter().map(|entry| &entry.exported));
    for name in names {
        if !exported.insert(name.clone()) {
            return Err(JsError::syntax(
                format!("{name:?} is exported more than once"),
                0,
            ));
        }
    }
    Ok(())
}

/// The early error for a `for` head whose lexical `names` the loop `body`
/// declares again with `var` (ECMA-262 14.7.1.1, 14.7.4.1, 14.7.5.1).
fn validate_head_against_body(names: &[String], body: &Statement) -> Result<(), JsError> {
    let mut var_names = BTreeSet::new();
    collect_var_names(body, &mut var_names);
    match names.iter().find(|name| var_names.contains(*name)) {
        Some(name) => Err(JsError::syntax(
            format!("binding {name:?} conflicts with a var declaration"),
            0,
        )),
        None => Ok(()),
    }
}

/// Early errors for declarations that clash within one statement list
/// (ECMA-262 14.2.1 for blocks, 15.2.1 for function bodies, 16.1.1 for scripts).
///
/// A lexical name (`let`, `const`, `class`, or a block-level function) may not
/// be declared twice, nor be declared by a `var` in the list or in a block
/// nested in it. In a function body or script (`top_level`), a function
/// declaration is var-scoped rather than lexical. A block-level function may
/// repeat only in sloppy code, and only when every declaration of that name is
/// a plain function (Annex B.3.2.4).
fn validate_declaration_conflicts<'a>(
    statements: impl IntoIterator<Item = &'a Statement>,
    top_level: bool,
    strict: bool,
) -> Result<(), JsError> {
    let mut lexical = BTreeSet::new();
    let mut block_functions = BTreeSet::new();
    let mut non_plain_functions = BTreeSet::new();
    let mut var_names = BTreeSet::new();
    let duplicate =
        |name: &str| JsError::syntax(format!("binding {name:?} is declared more than once"), 0);
    for statement in statements {
        match statement {
            Statement::Variable { kind, name, .. } if *kind != VariableKind::Var => {
                if !lexical.insert(name.clone()) {
                    return Err(duplicate(name));
                }
            }
            Statement::VariableList {
                kind, declarations, ..
            } => {
                for (target, _) in declarations {
                    for name in target.names() {
                        if *kind == VariableKind::Var {
                            var_names.insert(name);
                        } else if !lexical.insert(name.clone()) {
                            return Err(duplicate(&name));
                        }
                    }
                }
            }
            // A destructuring parameter's names are `var` names of the body.
            Statement::ParameterPattern { declarations, .. } => {
                for (target, _) in declarations {
                    var_names.extend(target.names());
                }
            }
            Statement::Class { name, .. } => {
                if !lexical.insert(name.clone()) {
                    return Err(duplicate(name));
                }
            }
            Statement::Function { name, kind, .. } => {
                if top_level {
                    var_names.insert(name.clone());
                } else {
                    // Annex B.3.2.4 lets sloppy code repeat a block-level name only when
                    // every declaration of it is a plain FunctionDeclaration. Strict code
                    // makes each one lexical (ECMA-262 14.2.1). A generator or async
                    // declaration is never repeatable.
                    let repeated = !block_functions.insert(name.clone());
                    if repeated
                        && (strict
                            || *kind != FunctionKind::Normal
                            || non_plain_functions.contains(name))
                    {
                        return Err(duplicate(name));
                    }
                    if *kind != FunctionKind::Normal {
                        non_plain_functions.insert(name.clone());
                    }
                }
            }
            other => collect_var_names(other, &mut var_names),
        }
    }
    for name in &block_functions {
        if lexical.contains(name) {
            return Err(duplicate(name));
        }
    }
    lexical.extend(block_functions);
    if let Some(name) = lexical.iter().find(|name| var_names.contains(*name)) {
        return Err(JsError::syntax(
            format!("binding {name:?} conflicts with a var declaration"),
            0,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Expr, Statement, parse};
    use crate::RuntimeLimits;
    use crate::lexer::tokenize;
    use std::sync::Arc;

    #[test]
    fn source_spans_and_declarations_survive_multiple_token_blocks() {
        let body = "call();".repeat(super::Tokens::BLOCK_LEN / 2 + 1);
        let arrow = format!("() => {{ {body} }}");
        let text = format!("let a = {arrow}; let b = 1;");
        let limits = RuntimeLimits::default();
        let tokens = tokenize(&text, &limits).unwrap();
        let (statements, _) = parse(Arc::from(text.as_str()), tokens, &limits).unwrap();
        let Statement::Variable {
            value: Some(Expr::Arrow { source, .. }),
            ..
        } = &statements[0]
        else {
            panic!("expected arrow");
        };
        assert_eq!(source.as_str(), arrow);
        // These expressions must still parse when their nested functions
        // finish bodies spanning several token blocks.
        for text in [
            format!("(a = function() {{ {body} }});"),
            format!("(a = function() {{ {body} }}) => a;"),
            format!("([a = function() {{ {body} }}] = []);"),
            format!("for (let [a = function() {{ {body} }}] = []; false;) {{}}"),
        ] {
            let tokens = tokenize(&text, &limits).unwrap();
            parse(Arc::from(text.as_str()), tokens, &limits).expect("nested function in a head");
        }
    }

    #[test]
    fn compact_expression_nodes_preserve_source_and_default_binding_shapes() {
        let source = "var fn = (x = 1) => ({ [x]: function named(n) { return (n, n + x); } });";
        let limits = RuntimeLimits::default();
        let tokens = tokenize(source, &limits).unwrap();
        let (statements, _) = parse(Arc::from(source), tokens, &limits).unwrap();
        let [
            Statement::Variable {
                value: Some(Expr::Arrow { body, source, .. }),
                ..
            },
        ] = statements.as_slice()
        else {
            panic!("expected arrow initializer");
        };
        assert_eq!(
            source.as_str(),
            "(x = 1) => ({ [x]: function named(n) { return (n, n + x); } })"
        );
        let [
            Statement::ParameterDefault { index: 0, .. },
            Statement::Return(Some(Expr::Object { properties, .. })),
        ] = body.as_ref()
        else {
            panic!("expected default marker and return value");
        };
        assert!(
            matches!(&properties[0].key, super::PropertyKey::Computed(name) if matches!(&**name, Expr::Identifier(x) if x == "x"))
        );
        let Expr::Function { body, source, .. } = &properties[0].value else {
            panic!("expected named function");
        };
        assert_eq!(source.as_str(), "function named(n) { return (n, n + x); }");
        assert!(
            matches!(body.as_ref(), [Statement::Return(Some(Expr::Sequence(sequence)))] if sequence.len() == 2)
        );
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn common_ast_and_token_payloads_stay_compact() {
        use std::mem::size_of;
        assert!(size_of::<super::Token>() <= 48);
        assert!(size_of::<Expr>() <= 80);
        assert!(size_of::<super::PropertyKey>() <= 32);
        assert!(size_of::<super::BindingTarget>() <= 48);
        assert!(size_of::<Statement>() <= 192);
    }

    #[test]
    fn parses_function_control_flow_and_return() {
        let tokens = tokenize(
            "function classify(value) { if (value > 1) { return 'high'; } return 'low'; }",
            &RuntimeLimits::default(),
        )
        .expect("source should tokenize");
        let statements = parse(Arc::from(""), tokens, &RuntimeLimits::default())
            .expect("source should parse")
            .0;
        assert!(
            matches!(statements.as_slice(), [Statement::Function { name, .. }] if name == "classify")
        );
    }

    #[test]
    fn parses_for_break_continue_and_new() {
        let tokens = tokenize(
            "for (let i = 0; i < 2; i = i + 1) { if (i === 1) continue; } new Factory(1);",
            &RuntimeLimits::default(),
        )
        .expect("source should tokenize");
        let statements = parse(Arc::from(""), tokens, &RuntimeLimits::default())
            .expect("source should parse")
            .0;
        assert!(matches!(statements.first(), Some(Statement::For { .. })));
        assert!(matches!(
            statements.get(1),
            Some(Statement::Expression(Expr::New { .. }))
        ));
    }

    #[test]
    fn parses_for_in_declarations_and_delete() {
        let tokens = tokenize(
            "for (var key in object) { delete object[key]; } for (const name in object) {}",
            &RuntimeLimits::default(),
        )
        .expect("source should tokenize");
        let statements = parse(Arc::from(""), tokens, &RuntimeLimits::default())
            .expect("source should parse")
            .0;
        assert!(matches!(
            statements.first(),
            Some(Statement::ForIn {
                kind: super::VariableKind::Var,
                name,
                ..
            }) if name == "key"
        ));
        assert!(matches!(
            statements.get(1),
            Some(Statement::ForIn {
                kind: super::VariableKind::Const,
                name,
                ..
            }) if name == "name"
        ));
    }

    #[test]
    fn strict_reserved_word_is_an_early_error() {
        let tokens = tokenize("\"use strict\"; var public = 1;", &RuntimeLimits::default())
            .expect("source should tokenize");
        let error = parse(Arc::from(""), tokens, &RuntimeLimits::default())
            .expect_err("strict error expected");
        assert_eq!(error.kind(), super::JsErrorKind::Syntax);
    }

    #[test]
    fn parses_unicode_escaped_variable_name() {
        let tokens = tokenize(r"let \u0061 = 1;", &RuntimeLimits::default())
            .expect("source should tokenize");
        let statements = parse(Arc::from(""), tokens, &RuntimeLimits::default())
            .expect("source should parse")
            .0;
        assert!(matches!(statements.as_slice(), [Statement::Variable { name, .. }] if name == "a"));
    }

    /// Whether `source` is refused as a Script with a `SyntaxError`, from the
    /// lexer or the parser.
    fn script_is_syntax_error(source: &str) -> bool {
        let limits = RuntimeLimits::default();
        tokenize(source, &limits)
            .and_then(|tokens| {
                parse(Arc::from(""), tokens, &limits).map(|(statements, _)| statements)
            })
            .is_err_and(|error| error.kind() == super::JsErrorKind::Syntax)
    }

    /// Whether `source` is refused as a Module with a `SyntaxError`.
    fn module_is_syntax_error(source: &str) -> bool {
        let limits = RuntimeLimits::default();
        tokenize(source, &limits)
            .and_then(|tokens| super::parse_module(Arc::from(""), tokens, &limits))
            .is_err_and(|error| error.kind() == super::JsErrorKind::Syntax)
    }

    #[test]
    fn duplicate_block_functions_are_early_errors_unless_both_are_plain_sloppy() {
        assert!(!script_is_syntax_error(
            "{ function f() {} function f() {} }"
        ));
        assert!(script_is_syntax_error(
            "\"use strict\"; { function f() {} function f() {} }"
        ));
        assert!(script_is_syntax_error(
            "{ async function f() {} function f() {} }"
        ));
        assert!(script_is_syntax_error(
            "{ function f() {} async function f() {} }"
        ));
        assert!(script_is_syntax_error(
            "{ function* f() {} function* f() {} }"
        ));
        assert!(script_is_syntax_error(
            "{ function f() {} function* f() {} }"
        ));
        assert!(script_is_syntax_error(
            "{ async function* f() {} async function f() {} }"
        ));
    }

    #[test]
    fn duplicate_switch_case_functions_are_early_errors_unless_both_are_plain_sloppy() {
        assert!(!script_is_syntax_error(
            "switch (0) { case 1: function f() {} default: function f() {} }"
        ));
        assert!(script_is_syntax_error(
            "switch (0) { case 1: function f() {} default: function* f() {} }"
        ));
        assert!(script_is_syntax_error(
            "switch (0) { case 1: async function f() {} default: function f() {} }"
        ));
    }

    #[test]
    fn a_switch_has_at_most_one_default_clause() {
        assert!(!script_is_syntax_error(
            "switch (0) { case 1: break; default: break; }"
        ));
        assert!(script_is_syntax_error(
            "switch (0) { default: break; default: break; }"
        ));
        assert!(script_is_syntax_error(
            "switch (0) { case 0: default: default: }"
        ));
    }

    #[test]
    fn top_level_function_declarations_may_repeat() {
        assert!(!script_is_syntax_error(
            "function f() {} async function f() {} function* f() {}"
        ));
        assert!(!script_is_syntax_error(
            "function g() { function f() {} function* f() {} }"
        ));
    }

    #[test]
    fn plain_function_as_if_clause_is_an_early_error_in_strict_code_only() {
        assert!(!script_is_syntax_error("if (true) function f() {}"));
        assert!(!script_is_syntax_error("if (true) {} else function g() {}"));
        assert!(script_is_syntax_error(
            "\"use strict\"; if (true) function f() {}"
        ));
        assert!(script_is_syntax_error(
            "\"use strict\"; if (false) ; else function f() {}"
        ));
        assert!(script_is_syntax_error(
            "function g() { 'use strict'; if (true) function f() {} }"
        ));
    }

    #[test]
    fn throw_requires_its_expression_on_the_same_line() {
        assert!(!script_is_syntax_error("throw 1;"));
        assert!(script_is_syntax_error("throw\n1;"));
    }

    #[test]
    fn import_and_export_declarations_are_refused_in_a_script() {
        assert!(script_is_syntax_error("export default null;"));
        assert!(script_is_syntax_error("import v from './x.js';"));
        assert!(script_is_syntax_error(
            "import defer * as ns from './x.js';"
        ));
        assert!(script_is_syntax_error("{ import v from './x.js'; }"));
        assert!(!script_is_syntax_error("var f = import('./x.js');"));
        assert!(!module_is_syntax_error("export default 1;"));
    }

    #[test]
    fn legacy_octal_numbers_are_early_errors_in_strict_code() {
        assert!(!script_is_syntax_error(
            "010; 08; 08.5; 0.5; 0; 1_0; 0.0_1;"
        ));
        assert!(script_is_syntax_error("\"use strict\"; 010;"));
        assert!(script_is_syntax_error("\"use strict\"; 07;"));
        assert!(script_is_syntax_error("\"use strict\"; 08;"));
        assert!(script_is_syntax_error("\"use strict\"; var x = 0123;"));
        assert!(script_is_syntax_error(
            "function f() { 'use strict'; return 00; }"
        ));
    }

    #[test]
    fn numeric_separators_are_refused_after_a_leading_zero() {
        assert!(script_is_syntax_error("00_0;"));
        assert!(script_is_syntax_error("07_0;"));
        assert!(script_is_syntax_error("08_0;"));
        assert!(script_is_syntax_error("09_0;"));
        assert!(script_is_syntax_error("0_1;"));
        assert!(!script_is_syntax_error("1_0;"));
    }

    #[test]
    fn legacy_octal_string_escapes_are_early_errors_in_strict_code() {
        assert!(!script_is_syntax_error(
            "'\\1'; '\\08'; '\\8'; '\\0'; '\\\\1';"
        ));
        assert!(script_is_syntax_error("\"use strict\"; '\\1';"));
        assert!(script_is_syntax_error("\"use strict\"; '\\08';"));
        assert!(script_is_syntax_error("\"use strict\"; '\\8';"));
        assert!(script_is_syntax_error("'use strict'; var s = '\\9';"));
    }

    #[test]
    fn legacy_octal_escape_in_a_directive_before_use_strict_is_an_early_error() {
        assert!(!script_is_syntax_error("function f() { '\\1'; }"));
        assert!(script_is_syntax_error(
            "function f() { '\\1'; 'use strict'; }"
        ));
        assert!(script_is_syntax_error(
            "(function() { 'asterisk: \\052'; 'use strict'; })"
        ));
        assert!(!script_is_syntax_error(
            "function f() { 'use strict'; 'a'; }"
        ));
    }

    #[test]
    fn legacy_octal_property_names_are_early_errors_in_strict_code() {
        assert!(!script_is_syntax_error("({ 010: 1, '\\1': 2 });"));
        assert!(script_is_syntax_error("'use strict'; ({ 010: 1 });"));
        assert!(script_is_syntax_error("'use strict'; ({ '\\1': 2 });"));
    }

    #[test]
    fn untagged_template_refuses_legacy_escapes_but_a_tag_accepts_them() {
        assert!(!script_is_syntax_error("tag`\\1\\8\\00`;"));
        assert!(!script_is_syntax_error("`\\0 \\n`;"));
        assert!(script_is_syntax_error("`\\00`;"));
        assert!(script_is_syntax_error("`\\8`;"));
        assert!(script_is_syntax_error("`\\9`;"));
        assert!(script_is_syntax_error("`\\1`;"));
    }

    #[test]
    fn strict_code_refuses_legacy_literals_inside_template_substitutions() {
        assert!(!script_is_syntax_error("`${'\\07'}`;"));
        assert!(script_is_syntax_error("'use strict'; `${'\\07'}`;"));
        assert!(script_is_syntax_error("'use strict'; `${010}`;"));
    }

    #[test]
    fn coalesce_cannot_be_combined_with_logical_operators_without_parentheses() {
        assert!(!script_is_syntax_error(
            "a ?? b ?? c; (a || b) ?? c; a ?? (b && c); a ?? b | c; a || b && c;"
        ));
        assert!(script_is_syntax_error("0 && 0 ?? true;"));
        assert!(script_is_syntax_error("0 || 0 ?? true;"));
        assert!(script_is_syntax_error("0 ?? 0 && true;"));
        assert!(script_is_syntax_error("0 ?? 0 || true;"));
        assert!(script_is_syntax_error("a ?? b || c;"));
    }

    #[test]
    fn unary_base_of_exponentiation_must_be_parenthesized() {
        assert!(!script_is_syntax_error(
            "(-3) ** 2; 2 ** -3; ++x ** 2; x ** 2 ** 3; (typeof 1) ** 2;"
        ));
        assert!(script_is_syntax_error("-3 ** 2;"));
        assert!(script_is_syntax_error("+1 ** 2;"));
        assert!(script_is_syntax_error("!1 ** 2;"));
        assert!(script_is_syntax_error("~3 ** 2;"));
        assert!(script_is_syntax_error("typeof 1 ** 2;"));
        assert!(script_is_syntax_error("void 1 ** 2;"));
        assert!(script_is_syntax_error("delete o.p ** 2;"));
        assert!(script_is_syntax_error("2 ** -1 ** 2;"));
        assert!(script_is_syntax_error(
            "async function f() { await 1 ** 2; }"
        ));
        assert!(!script_is_syntax_error(
            "async function f() { (await 1) ** 2; }"
        ));
    }

    #[test]
    fn restricted_function_names_are_early_errors_in_strict_code() {
        assert!(!script_is_syntax_error(
            "function eval() {} (function arguments() {});"
        ));
        assert!(script_is_syntax_error("function eval() { 'use strict'; }"));
        assert!(script_is_syntax_error(
            "function arguments() { 'use strict'; }"
        ));
        assert!(script_is_syntax_error("'use strict'; function eval() {}"));
        assert!(script_is_syntax_error(
            "(function arguments() { 'use strict'; });"
        ));
        assert!(script_is_syntax_error(
            "'use strict'; (function eval() {});"
        ));
        assert!(script_is_syntax_error(
            "'use strict'; (async function arguments() {});"
        ));
        assert!(script_is_syntax_error(
            "class C { m() { return function arguments() {}; } }"
        ));
    }

    #[test]
    fn lexical_body_declarations_may_not_repeat_a_parameter() {
        assert!(!script_is_syntax_error("function f(a) { var a; }"));
        assert!(!script_is_syntax_error("function f(a) { function a() {} }"));
        assert!(!script_is_syntax_error("function f(a) { { let a; } }"));
        assert!(!script_is_syntax_error("function f(a) { let b; }"));
        assert!(script_is_syntax_error("function f(a) { let a; }"));
        assert!(script_is_syntax_error("function f(a) { const a = 1; }"));
        assert!(script_is_syntax_error("function f(a) { class a {} }"));
        assert!(script_is_syntax_error("function f({ a }) { let a; }"));
        assert!(script_is_syntax_error("function* g(a) { const a = 3; }"));
        assert!(script_is_syntax_error("async function h(a) { let a; }"));
        assert!(script_is_syntax_error("(async function* k(a) { let a; });"));
        assert!(script_is_syntax_error("(a) => { let a; };"));
        assert!(script_is_syntax_error("async (a) => { let a; };"));
        assert!(script_is_syntax_error("({ m(a) { let a; } });"));
        assert!(script_is_syntax_error("class C { m(a) { let a; } }"));
    }

    #[test]
    fn only_literal_spread_accepts_a_trailing_comma() {
        for source in [
            "const a = [...xs,], b = {...obj,};",
            "const [head, ...[second]] = xs;",
            "const {x, ...rest} = obj;",
            "[a, b,] = arr; ({a, b,} = obj);",
            "for ([a, ...b] of arr) {}",
            "for (const {x, ...rest} of arr) {}",
            "for ([x = [...ys,]] of arr) {}",
        ] {
            assert!(!script_is_syntax_error(source), "{source}");
        }
        for source in [
            "[...x,] = arr;",
            "([...x,] = arr);",
            "({ ...x, } = obj);",
            "[{ a: [...x,] }] = arr;",
            "for ([...x,] in arr) {}",
            "for ([...x,] of arr) {}",
            "for (const [...x,] of arr) {}",
            "const [...x,] = arr;",
            "const { ...x, } = obj;",
            "const { ...[x] } = obj;",
            "function f([...rest,]) {}",
            "({ ...rest, }) => 1;",
        ] {
            assert!(script_is_syntax_error(source), "{source}");
        }
    }

    #[test]
    fn for_head_patterns_do_not_parse_their_initializers_twice() {
        let text = "for (let [x = function() { return 1; }] = [], y = 1; false;) {}";
        let limits = RuntimeLimits {
            max_statements: 2,
            ..RuntimeLimits::default()
        };
        let tokens = tokenize(text, &limits).unwrap();
        let (statements, _) = parse(Arc::from(text), tokens, &limits).unwrap();
        let [
            Statement::For {
                initializer: Some(initializer),
                ..
            },
        ] = statements.as_slice()
        else {
            panic!("expected a for statement");
        };
        assert!(
            matches!(initializer.as_ref(), Statement::VariableList { declarations, .. } if declarations.len() == 2)
        );
        let limits = RuntimeLimits {
            max_statements: 1,
            ..limits
        };
        let tokens = tokenize(text, &limits).unwrap();
        let error = parse(Arc::from(text), tokens, &limits).unwrap_err();
        assert_eq!(error.kind(), crate::JsErrorKind::ResourceLimit);
    }

    #[test]
    fn loop_heads_restore_in_for_nested_expressions_and_allow_sloppy_let() {
        for source in [
            "for (let = 1; false;) {}",
            "for (let in obj) {}",
            "for (let.x in obj) {}",
            "for (var x in null) let\n{}",
            "for ([x = 'k' in obj] of [[]]) {}",
            "for (const [x = 'k' in obj] of [[]]) {}",
            "for (let {x = 'k' in obj} = {}; false;) {}",
            "for (x['k' in obj]; false;) {}",
            "for (x?.['k' in obj]; false;) {}",
            "for (new x['k' in obj](); false;) {}",
            "for (let y = ok ? 'k' in obj : false; false;) {}",
            "for (let f = () => { return 'k' in obj; }; false;) {}",
        ] {
            assert!(!script_is_syntax_error(source), "{source}");
        }
        for source in [
            "for (let of []) {}",
            "for (let.x of []) {}",
            "for (let [x]; false;) {}",
            "for (let x = 1 in obj) {}",
            "'use strict'; for (let in obj) {}",
            "'use strict'; for (var x in null) let\n{}",
        ] {
            assert!(script_is_syntax_error(source), "{source}");
        }
    }

    #[test]
    fn nested_assignments_charge_each_statement_once() {
        let text = format!(
            "var x={}function(){{return 1;}}{};",
            "(a=".repeat(17),
            ")".repeat(17)
        );
        let limits = RuntimeLimits {
            max_statements: 2,
            ..RuntimeLimits::default()
        };
        let tokens = tokenize(&text, &limits).unwrap();
        parse(Arc::from(text.as_str()), tokens, &limits).unwrap();
        let limits = RuntimeLimits {
            max_statements: 1,
            ..limits
        };
        let tokens = tokenize(&text, &limits).unwrap();
        let error = parse(Arc::from(text.as_str()), tokens, &limits).unwrap_err();
        assert_eq!(error.kind(), crate::JsErrorKind::ResourceLimit);
    }

    #[test]
    fn arrow_heads_use_formal_parameters_even_in_nested_contexts() {
        for source in [
            "(...[x, y]) => x + y;",
            "async (...{length}) => length;",
            "async => async;",
            "var f = (x = (y) => y, z = `${(foo(1))}`) /* gap */ => x(z);",
            "for (var f = (x = 'x' in {}) => x; false;) {}",
            "for (var f = function(x = 'x' in {}) {}; false;) {}",
            "async function f() { (x = await 1); (x = async () => await 1) => x; }",
        ] {
            assert!(!script_is_syntax_error(source), "{source}");
        }
        for source in [
            "(...[x],) => x;",
            "(...[x,x]) => x;",
            "(x, ...[x]) => x;",
            "async ({x = await}) => x;",
            "async ({[await]: x}) => x;",
            "async (...[await]) => 1;",
            "async function f() { ([x = await 1]) => x; }",
            "function* g() { ({x = yield 1}) => x; }",
            "async function f() { (x = `${await 1}`) => x; }",
            "(a + b) => a;",
            "((x)) => x;",
        ] {
            assert!(script_is_syntax_error(source), "{source}");
        }
    }

    #[test]
    fn arrow_heads_reject_a_line_break_before_the_arrow() {
        assert!(!script_is_syntax_error("var f = (a) => a; var g = x => x;"));
        assert!(script_is_syntax_error("var af = x\n=> x;"));
        assert!(script_is_syntax_error("var af = ()\n=> {};"));
        assert!(script_is_syntax_error("var af = (x)\n=> x;"));
    }

    #[test]
    fn async_keyword_does_not_start_an_arrow_across_a_line_break() {
        assert!(!script_is_syntax_error(
            "var f = async (a) => a; var g = async a => a;"
        ));
        assert!(!script_is_syntax_error("async(a);"));
        assert!(script_is_syntax_error("async\n(foo) => { };"));
    }

    #[test]
    fn arrow_parameters_are_checked_as_binding_names() {
        assert!(script_is_syntax_error("var af = enum => 1;"));
        assert!(script_is_syntax_error("var o = ({ extends }) => 0;"));
        assert!(script_is_syntax_error("function* g() { (yield) => 1; }"));
        assert!(script_is_syntax_error("async (await) => 1;"));
        assert!(!script_is_syntax_error(
            "var af = (yield) => 1; async(await);"
        ));
    }

    #[test]
    fn yield_and_await_expressions_are_not_arrow_parameter_defaults() {
        assert!(script_is_syntax_error(
            "function* g() { (x = yield) => {}; }"
        ));
        assert!(script_is_syntax_error(
            "async function f() { (x = await 1) => {}; }"
        ));
        assert!(!script_is_syntax_error(
            "function* g() { (x = function*() { yield; }) => x; }"
        ));
        assert!(!script_is_syntax_error(
            "async function f() { (x = async () => { await 1; }) => x; }"
        ));
    }

    #[test]
    fn a_parenthesised_assignment_containing_await_or_yield_is_not_an_arrow_head() {
        // The same text is an arrow head only when `=>` follows; without it,
        // `await`/`yield` are ordinary operators of the enclosing function.
        assert!(!script_is_syntax_error(
            "async function f() { let x; (x = await 1); }"
        ));
        assert!(!script_is_syntax_error(
            "function* g() { let x; (x = yield); }"
        ));
        assert!(!script_is_syntax_error(
            "async function f() { let x; let y = (x = await 1) + 2; }"
        ));
    }

    #[test]
    fn async_arrow_heads_may_not_use_await_as_a_name() {
        assert!(script_is_syntax_error("var f = async (a = await) => 1;"));
        assert!(script_is_syntax_error(
            "var f = async (a = await => 0) => 1;"
        ));
        assert!(script_is_syntax_error("var f = async (await) => 1;"));
        assert!(!script_is_syntax_error("var f = async (a = b) => 1;"));
    }

    #[test]
    fn function_names_follow_the_enclosing_await_and_yield_context() {
        assert!(script_is_syntax_error(
            "async function foo() { function await() {} }"
        ));
        assert!(script_is_syntax_error(
            "function* g() { function yield() {} }"
        ));
        assert!(!script_is_syntax_error(
            "function await() {} async function f() {}"
        ));
    }

    #[test]
    fn class_method_parameters_are_checked_as_strict_code() {
        assert!(script_is_syntax_error(
            "class Foo { async foo(arguments) {} }"
        ));
        assert!(!script_is_syntax_error(
            "var o = { async foo(arguments) {} };"
        ));
    }

    #[test]
    fn duplicate_prototype_setters_are_early_errors_only_for_object_literals() {
        for invalid in [
            "({__proto__:null, '__proto__':null});",
            "({outer:{__proto__:null,__proto__:null}});",
            "({x = {__proto__:null,__proto__:null}} = object);",
            "({[({__proto__:null,__proto__:null})]:x} = object);",
        ] {
            assert!(script_is_syntax_error(invalid), "{invalid}");
        }
        for valid in [
            "({__proto__:null,['__proto__']:1,['__proto__']:2});",
            "var __proto__; ({__proto__:null,__proto__,__proto__(){}});",
            "({__proto__:null,get __proto__(){},set __proto__(v){}});",
            "({__proto__:a,'__proto__':b}=object);",
            "({outer:{__proto__:a,__proto__:b}}=object);",
            "for ({__proto__:a,__proto__:b} of objects) {}",
            "var {__proto__:a,__proto__:b}=object;",
        ] {
            assert!(!script_is_syntax_error(valid), "{valid}");
        }
    }

    #[test]
    fn class_field_initializers_do_not_inherit_await_or_yield_expression_grammar() {
        for valid in [
            "var await=1; async function f(){return class{x=await}};",
            "async()=>class{[await 1]=2};",
            "class C{x=async()=>await 1};",
            "function* g(){return class{[yield 1]=2}};",
            "class C{x=function*(){yield 1}};",
        ] {
            assert!(!script_is_syntax_error(valid), "{valid}");
        }
        for invalid in [
            "async()=>class{x=await 1};",
            "async()=>class{static x=await 1};",
            "function* g(){return class{x=yield 1}};",
        ] {
            assert!(script_is_syntax_error(invalid), "{invalid}");
        }
        assert!(module_is_syntax_error("async()=>class{x=await};"));
        assert!(module_is_syntax_error("async()=>class{x=await 1};"));
        assert!(!module_is_syntax_error("async()=>class{[await 1]=2};"));
    }

    #[test]
    fn object_accessors_take_the_right_number_of_parameters() {
        assert!(!script_is_syntax_error(
            "({ get a() {}, set a(v) {}, set b(v = 1) {} });"
        ));
        assert!(script_is_syntax_error("({ get a(x) {} });"));
        assert!(script_is_syntax_error("({ set a() {} });"));
        assert!(script_is_syntax_error("({ set a(x, y) {} });"));
        assert!(script_is_syntax_error("({ set a(...x) {} });"));
    }

    #[test]
    fn a_member_name_after_a_dot_is_an_identifier_name() {
        assert!(!script_is_syntax_error("a.if; a.b; a?.c;"));
        assert!(script_is_syntax_error("a.'x';"));
        assert!(script_is_syntax_error("a.1;"));
    }

    #[test]
    fn for_of_takes_an_assignment_expression_and_is_not_async() {
        assert!(!script_is_syntax_error("for (var x of [1]) ;"));
        assert!(!script_is_syntax_error("for (x of [1]) ;"));
        assert!(!script_is_syntax_error("var async; for ((async) of [1]) ;"));
        assert!(script_is_syntax_error("for (let x of [], []) {}"));
        assert!(script_is_syntax_error("for (var x of [], []) {}"));
        assert!(script_is_syntax_error("var async; for (async of [1]) ;"));
    }

    #[test]
    fn a_parenthesized_literal_is_not_a_destructuring_pattern() {
        assert!(!script_is_syntax_error("var a; (a) = 1; ({ x: a } = {});"));
        assert!(script_is_syntax_error("({}) = 1;"));
        assert!(script_is_syntax_error("var f = () => ({}) = 1;"));
    }

    #[test]
    fn catch_parameters_are_distinct_and_not_redeclared_by_the_block() {
        assert!(!script_is_syntax_error("try {} catch (e) { var e; }"));
        assert!(!script_is_syntax_error("try {} catch ([a, b]) { let c; }"));
        assert!(script_is_syntax_error("try {} catch ([x, x]) {}"));
        assert!(script_is_syntax_error(
            "try {} catch ([x]) { for(var x in {}) {} }"
        ));
        assert!(!script_is_syntax_error(
            "try {} catch (x) { for(var x in {}) {} }"
        ));
        assert!(script_is_syntax_error("try {} catch (x) { let x; }"));
        assert!(script_is_syntax_error(
            "try {} catch (e) { function e() {} }"
        ));
        assert!(script_is_syntax_error(
            "class C { static { try {} catch (await) {} } }"
        ));
    }

    #[test]
    fn new_target_needs_an_ordinary_function_or_a_class_initializer() {
        assert!(script_is_syntax_error("() => { new.target; };"));
        assert!(script_is_syntax_error("new.target;"));
        assert!(!script_is_syntax_error(
            "function f() { () => new.target; }"
        ));
        assert!(!script_is_syntax_error("class C { x = new.target; }"));
        assert!(!script_is_syntax_error(
            "class C { static { new.target; } }"
        ));
    }

    #[test]
    fn static_block_refuses_await_as_a_shorthand_binding() {
        assert!(script_is_syntax_error(
            "class C { static { var {await} = {}; } }"
        ));
        assert!(!script_is_syntax_error("var {await} = {};"));
    }

    #[test]
    fn a_line_terminator_ends_a_single_line_comment() {
        assert!(script_is_syntax_error("// comment\rthis is code"));
        assert!(script_is_syntax_error("// comment\u{2028}this is code"));
        assert!(!script_is_syntax_error("// comment\r\nvar x = 1;"));
    }

    #[test]
    fn module_code_is_strict_and_reserves_await() {
        assert!(module_is_syntax_error("var public;"));
        assert!(module_is_syntax_error("yield;"));
        assert!(module_is_syntax_error("new await;"));
        assert!(module_is_syntax_error("\\u0061wait 0;"));
        assert!(module_is_syntax_error("function f() { await; }"));
        assert!(module_is_syntax_error("var await;"));
        assert!(!module_is_syntax_error("var x = 1; var y = await x;"));
        assert!(!script_is_syntax_error("var await = 1; await;"));
        assert!(!script_is_syntax_error("var \\u0061wait = 1;"));
        assert!(script_is_syntax_error(
            "async function f() { void \\u0061wait; }"
        ));
        assert!(!script_is_syntax_error("public; yield; eval;"));
        assert!(script_is_syntax_error("'use strict'; public;"));
        assert!(script_is_syntax_error("'use strict'; yield;"));
    }

    #[test]
    fn module_top_level_functions_are_lexical() {
        assert!(module_is_syntax_error("function x() {} function x() {}"));
        assert!(module_is_syntax_error(
            "function x() {} async function x() {}"
        ));
        assert!(module_is_syntax_error("var f; function f() {}"));
        assert!(module_is_syntax_error("export default function () {}();"));
        assert!(module_is_syntax_error(
            "class AG {} export default async function * AG() {}"
        ));
        assert!(!module_is_syntax_error(
            "export default async function * () {}"
        ));
        assert!(!module_is_syntax_error("export default function () {}"));
        assert!(!module_is_syntax_error("export default function f() {}"));
    }

    #[test]
    fn escaped_contextual_keywords_are_identifiers_in_module_syntax() {
        assert!(module_is_syntax_error("export {} \\u0066rom './x.js';"));
        assert!(module_is_syntax_error("import {} \\u0066rom './x.js';"));
        assert!(module_is_syntax_error(
            "import* \\u0061s self from './x.js';"
        ));
        assert!(module_is_syntax_error("var a; export { a \\u0061s b };"));
        assert!(!module_is_syntax_error("var a; export { a as b };"));
    }

    #[test]
    fn import_meta_is_not_an_assignment_target() {
        assert!(module_is_syntax_error("import.meta = 0;"));
        assert!(module_is_syntax_error("import.meta++;"));
        assert!(module_is_syntax_error("for (import.meta of null) ;"));
        assert!(module_is_syntax_error("import.m\\u0065ta;"));
        assert!(module_is_syntax_error("({ ...import.meta } = {});"));
        assert!(!module_is_syntax_error("var m = import.meta;"));
    }

    #[test]
    fn exported_names_are_unique() {
        assert!(module_is_syntax_error("var x; export { x }; export { x };"));
        assert!(module_is_syntax_error(
            "var x, y; export { x as z }; export { y as z };"
        ));
        assert!(module_is_syntax_error(
            "var x, y; export default x; export { y as default };"
        ));
        assert!(module_is_syntax_error("export var a, a;"));
        assert!(module_is_syntax_error(
            "export function f() {} export function *f() {}"
        ));
        assert!(!module_is_syntax_error(
            "var x, y; export { x as z, y as w };"
        ));
    }

    #[test]
    fn exported_local_names_are_declared_by_the_module() {
        assert!(module_is_syntax_error("export { Number };"));
        assert!(module_is_syntax_error("export { unresolvable };"));
        assert!(!module_is_syntax_error("var x; export { x };"));
        assert!(!module_is_syntax_error("{ var x; } export { x };"));
        assert!(!module_is_syntax_error(
            "import { x } from './x.js'; export { x };"
        ));
    }

    #[test]
    fn import_bindings_are_strict_names_bound_once() {
        assert!(module_is_syntax_error(
            "import { arguments } from './x.js';"
        ));
        assert!(module_is_syntax_error("import { eval } from './x.js';"));
        assert!(module_is_syntax_error("import { x, y as x } from 'z';"));
        assert!(module_is_syntax_error("import { x } from 'z'; let x;"));
        assert!(!module_is_syntax_error("import { x, y as z } from 'z';"));
    }

    #[test]
    fn string_export_names_need_a_from_clause_for_a_local_name() {
        assert!(module_is_syntax_error(
            "function foo() {} export { \"foo\" as \"bar\" };"
        ));
        assert!(!module_is_syntax_error(
            "export { \"foo\" as \"bar\" } from './x.js';"
        ));
    }

    #[test]
    fn binary_operators_preserve_precedence_and_associativity() {
        fn shape(expr: &Expr) -> String {
            match expr {
                Expr::Identifier(name) => name.clone(),
                Expr::Binary {
                    operator,
                    left,
                    right,
                    ..
                } => {
                    format!("({} {operator:?} {})", shape(left), shape(right))
                }
                _ => panic!("unexpected expression: {expr:?}"),
            }
        }
        let limits = RuntimeLimits::default();
        for (source, expected) in [
            (
                "a | b ^ c & d == e < f << g + h * i ** j",
                "(a BitwiseOr (b BitwiseXor (c BitwiseAnd (d Equal (e Less (f LeftShift (g Add (h Multiply (i Exponentiate j)))))))))",
            ),
            (
                "a - b + c * d / e % f",
                "((a Subtract b) Add (((c Multiply d) Divide e) Remainder f))",
            ),
            ("a ** b ** c", "(a Exponentiate (b Exponentiate c))"),
            ("a >>> b >> c", "((a UnsignedRightShift b) RightShift c)"),
            (
                "a in b === c instanceof d",
                "((a In b) StrictEqual (c Instanceof d))",
            ),
            (
                "a || b | c && d",
                "(a LogicalOr ((b BitwiseOr c) LogicalAnd d))",
            ),
            ("a ?? b | c", "(a Nullish (b BitwiseOr c))"),
            ("(a + b) * c", "((a Add b) Multiply c)"),
        ] {
            let tokens = tokenize(source, &limits).unwrap();
            let (statements, _) = parse(Arc::from(source), tokens, &limits).unwrap();
            let [Statement::Expression(expression)] = statements.as_slice() else {
                panic!("expected expression: {source}");
            };
            assert_eq!(shape(expression), expected, "{source}");
        }
    }

    #[test]
    fn private_name_in_tests_a_shift_expression_outside_a_for_head() {
        assert!(!script_is_syntax_error(
            "class C { #x; m(a) { return #x in this && a < 1 || #x in a + 1; } }"
        ));
        assert!(!script_is_syntax_error(
            "class C { #x; m() { return (#x in this) < 1; } }"
        ));
        assert!(script_is_syntax_error(
            "class C { #x; m() { for (#x in this;;) break; } }"
        ));
        assert!(script_is_syntax_error(
            "class C { #x; m() { return #x in #x in this; } }"
        ));
        assert!(script_is_syntax_error(
            "class C { #x; m() { return 1 < #x in this; } }"
        ));
        assert!(script_is_syntax_error("#x in this;"));
    }

    #[test]
    fn import_is_a_reserved_word_as_a_binding_or_a_bare_name() {
        assert!(script_is_syntax_error("var import = 1;"));
        assert!(script_is_syntax_error("var o = { import };"));
        assert!(script_is_syntax_error("import;"));
        assert!(!script_is_syntax_error("var o = { import: 1 };"));
        assert!(!script_is_syntax_error("var o = {}; o.import = 1;"));
    }
}
