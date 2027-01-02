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

use crate::JsBigInt;
use crate::JsError;
use crate::JsErrorKind;
use crate::JsSymbol;
use crate::JsValue;
use crate::ObjectId;
use crate::PropertyDescriptor;
use crate::Realm;
use crate::annex_b::collect_hoisted_names;
use crate::annex_b::labelled_function;
use crate::parser::BinaryOp;
use crate::parser::BindingPattern;
use crate::parser::BindingTarget;
use crate::parser::CatchClause;
use crate::parser::Expr;
use crate::parser::FunctionKind;
use crate::parser::ObjectAccessorKind;
use crate::parser::ObjectProperty;
use crate::parser::PARAMETER_DEFAULT_MARKER;
use crate::parser::PARAMETER_REST_MARKER;
use crate::parser::PropertyKey;
use crate::parser::SourceSpan;
use crate::parser::Statement;
use crate::parser::UnaryOp;
use crate::parser::VariableKind;
use crate::parser::body_observes_arguments;
use crate::parser::collect_var_names;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::array::array_index;
use crate::runtime::builtins::dom::css_prop_from_member;
use crate::runtime::builtins::dom::html_element_type;
use crate::runtime::builtins::dom::is_element_node;
use crate::runtime::builtins::dom::is_text_node;
use crate::runtime::builtins::dom::is_valid_property_name;
use crate::runtime::builtins::dom::node_attribute_property;
use crate::runtime::builtins::dom::node_boolean_property;
use crate::runtime::builtins::dom::window_reflecting_body_handler;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::runtime::builtins::hyperlink::is_hyperlink_component;
use crate::runtime::builtins::object::PropertyName;
use crate::runtime::builtins::reflect::is_document_colour;
use crate::runtime::builtins::style::STYLE_METHOD_PROPERTIES;
use crate::runtime::convert::abstract_equal;
use crate::runtime::convert::bitwise_binary;
use crate::runtime::convert::relational_compare;
use crate::runtime::convert::required_argument;
use crate::runtime::convert::shift_left;
use crate::runtime::convert::shift_right;
use crate::runtime::convert::strict_equal;
use crate::runtime::convert::to_int32;
use crate::runtime::convert::to_number;
use crate::runtime::convert::unsigned_shift_right;
use crate::runtime::coroutine_run::Resume;
use crate::runtime::types;
use crate::runtime::types::ActivationPlan;
use crate::runtime::types::ArgumentsMap;
use crate::runtime::types::Binding;
use crate::runtime::types::CallFrame;
use crate::runtime::types::ClassFrame;
use crate::runtime::types::Environment;
use crate::runtime::types::EnvironmentRecord;
use crate::runtime::types::FunctionFlags;
use crate::runtime::types::GlobalBinding;
use crate::runtime::types::ThisContext;
use crate::runtime::types::UserFunction;
use crate::utf16::JsString;
use crate::value::ErrorKind;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use crate::value::PropertyNameKey;
use crate::value::RealmRecord;
use crate::value::TypedKey;
use crate::value::canonical_index;
use crate::value::is_canonical_index;
use render_css::supports::cssom_property_name_supported;
use render_dom::Dom;
use render_dom::NodeKind;
use render_html::serialize_html_fragment;
use render_html::serialize_html_node;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::hash_map::Entry;

/// Logs a native DOM/builtin dispatch that took long enough to explain a
/// stalled script turn. The interpreter step counter does not see time spent
/// inside one native call, so a turn can report a handful of steps and still
/// block the event loop for hundreds of milliseconds.
struct NativeSlowTrace {
    function: NativeFunction,
    started: std::time::Instant,
}

impl Drop for NativeSlowTrace {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        if elapsed >= std::time::Duration::from_millis(50) {
            eprintln!("render-js slow native {:?} took {elapsed:?}", self.function);
        }
    }
}
use std::rc::Rc;

/// The prelude global the evaluator calls around native node property writes.
const CUSTOM_ELEMENT_REACTION: &str = "__customElementReaction";

/// Coercion hint passed to `ToPrimitive` (`Symbol.toPrimitive` receives the
/// name, `OrdinaryToPrimitive` uses the method order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrimitiveHint {
    Default,
    Number,
    String,
}

impl PrimitiveHint {
    const fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Number => "number",
            Self::String => "string",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum Completion {
    Normal(JsValue),
    Return(JsValue),
    /// The active strict activation owns a prepared tail-call request.
    TailCall,
    /// A `break` and the value it carries. `None` is an empty completion value,
    /// which the statements around the break fill in (ECMA-262 6.2.4 `UpdateEmpty`).
    Break(Option<String>, Option<JsValue>),
    /// A `continue` and the value it carries, with the same meaning as for `Break`.
    Continue(Option<String>, Option<JsValue>),
}

/// A real call reference and already evaluated `ArgumentsList`, kept alive
/// independently of the lexical frame that is about to disappear.
#[derive(Debug)]
pub(super) struct TailCallRequest {
    pub(super) callee: ObjectId,
    pub(super) receiver: JsValue,
    pub(super) arguments: Vec<JsValue>,
}

#[derive(Debug)]
pub(super) struct TailCallFrame {
    depth: usize,
    allowed: bool,
    pub(super) pending: Option<TailCallRequest>,
}

enum InvocationOutcome {
    Value(JsValue),
    Tail(TailCallRequest),
}

#[derive(Clone, Debug)]
pub(super) enum AssignmentReference {
    /// An identifier, resolved when the reference is created (ECMA-262
    /// 13.15.2 evaluates the target before the value), so a write goes to the
    /// record that was found even if the value expression changes the scope.
    /// `scope` is `None` for the global environment.
    Binding {
        name: String,
        scope: Option<usize>,
    },
    /// A property reference whose base and key are evaluated but not converted.
    /// `ToObject(base)` and `ToPropertyKey(key)` run when the reference is read or
    /// written (ECMA-262 6.2.5.5 `GetValue` and 6.2.5.6 `PutValue`), so a right-hand side
    /// or an earlier destructuring step runs before either conversion.
    /// [`Self::settle_reference`] performs the conversions once.
    Pending {
        base: JsValue,
        key: JsValue,
    },
    Property {
        object: ObjectId,
        property: String,
    },
    SymbolProperty {
        object: ObjectId,
        symbol: JsSymbol,
    },
    PrimitiveProperty {
        object: ObjectId,
        receiver: JsValue,
        key: PropertyName,
    },
    Private {
        object: ObjectId,
        name: String,
    },
    /// A `super` property. The base is the home object's prototype as it was when the
    /// reference was made, and `receiver` is the `this` it was made with.
    SuperProperty {
        base: Option<ObjectId>,
        receiver: JsValue,
        property: PropertyName,
    },
}

impl AssignmentReference {
    /// Receivers and unconverted keys may be held only by the reference.
    /// Ordinary destructuring pins them for the step; coroutine patterns
    /// keep them in traced hidden bindings across suspension.
    pub(super) fn object_roots(&self) -> [Option<ObjectId>; 2] {
        fn object(value: &JsValue) -> Option<ObjectId> {
            match value {
                JsValue::Object(object) => Some(*object),
                _ => None,
            }
        }
        match self {
            Self::Binding { .. } => [None, None],
            Self::Pending { base, key } => [object(base), object(key)],
            Self::Property { object, .. }
            | Self::SymbolProperty { object, .. }
            | Self::Private { object, .. } => [Some(*object), None],
            Self::PrimitiveProperty {
                object: base,
                receiver,
                ..
            } => [Some(*base), object(receiver)],
            Self::SuperProperty { base, receiver, .. } => [*base, object(receiver)],
        }
    }
}

/// One live iterator being consumed by an array binding pattern.
///
/// An array pattern cannot be lowered to indexed member access, because the
/// specification's `IteratorBindingInitialization` pulls values one at a time
/// through `@@iterator` and *stops early*: `[a] = fiveThings` calls `next`
/// once and then closes the iterator. Draining into an array first would call
/// `next` five times, and would never terminate on an infinite generator. So
/// the pattern holds this state instead.
struct ArrayDestructuring {
    iterator: ObjectId,
    // GetIteratorFromMethod records Get(iterator, "next") without checking
    // callability. An empty pattern or abrupt target evaluation may close
    // this iterator without ever invoking next.
    next: JsValue,
    done: bool,
}

impl ArrayDestructuring {
    /// `GetIterator(value, sync)`. A source with no `@@iterator` is a
    /// `TypeError`, not an empty list.
    fn open(runtime: &mut JsRuntime, dom: &mut Dom, value: &JsValue) -> Result<Self, JsError> {
        // Every source follows its actual iterator protocol, including String
        // and Array; overriding @@iterator must remain observable.
        match runtime.get_iterator_record(dom, value)? {
            Some((iterator, next)) => Ok(Self {
                iterator,
                next,
                done: false,
            }),
            None => Err(JsError::type_error(format!(
                "{} is not iterable",
                describe_source(value)
            ))),
        }
    }

    /// `IteratorStep`, returning `undefined` once the source is exhausted so
    /// a short source binds `undefined` rather than failing.
    fn next(&mut self, runtime: &mut JsRuntime, dom: &mut Dom) -> Result<JsValue, JsError> {
        if self.done {
            return Ok(JsValue::Undefined);
        }
        if let Some(value) = self.step(runtime, dom, true)? {
            Ok(value)
        } else {
            self.done = true;
            Ok(JsValue::Undefined)
        }
    }

    /// An elision advances through `IteratorStep`, not `IteratorStepValue`:
    /// the discarded result's value getter must not be invoked.
    fn elide(&mut self, runtime: &mut JsRuntime, dom: &mut Dom) -> Result<(), JsError> {
        if !self.done {
            let _ = self.step(runtime, dom, false)?;
        }
        Ok(())
    }

    /// Drain what is left into a real `Array`, which is what a rest element
    /// binds even when the source was a typed array or a `Set`.
    fn rest(&mut self, runtime: &mut JsRuntime, dom: &mut Dom) -> Result<ObjectId, JsError> {
        let pinned = runtime.transient_roots.len();
        let result = (|| {
            let mut values = Vec::new();
            while !self.done {
                match self.step(runtime, dom, true)? {
                    Some(value) => {
                        runtime.pin_value(&value);
                        values.push(value);
                    }
                    None => self.done = true,
                }
            }
            runtime.create_array_from_values(&values)
        })();
        runtime.transient_roots.truncate(pinned);
        result
    }

    /// `IteratorClose`, for a pattern that finished before the source did.
    ///
    /// Never fails: a throwing `return` must not mask the completion that
    /// prompted the close, which is why both this and the call are discarded.
    fn close(&mut self, runtime: &mut JsRuntime, dom: &mut Dom) {
        if self.done {
            return;
        }
        self.done = true;
        let iterator = self.iterator;
        let return_method = runtime
            .get_member(dom, iterator, "return")
            .ok()
            .filter(|value| {
                matches!(value, JsValue::Object(object)
                    if JsRuntime::is_callable_object(*object, &runtime.realm))
            });
        if let Some(JsValue::Object(return_method)) = return_method {
            let _ = runtime.call_with_this(dom, return_method, &[], JsValue::Object(iterator));
        }
    }

    /// `IteratorClose` for a pattern that finished normally (ECMA-262 7.4.11
    /// with a normal completion). Unlike `close`, a throwing `return` propagates,
    /// and so does a result that is not an object.
    fn close_normal(&mut self, runtime: &mut JsRuntime, dom: &mut Dom) -> Result<(), JsError> {
        if self.done {
            return Ok(());
        }
        self.done = true;
        let iterator = self.iterator;
        let Some(return_method) = runtime.get_method(dom, iterator, "return")? else {
            return Ok(());
        };
        let result = runtime.call_with_this(dom, return_method, &[], JsValue::Object(iterator))?;
        if matches!(result, JsValue::Object(_)) {
            Ok(())
        } else {
            Err(JsError::type_error(
                "iterator return() must produce an object",
            ))
        }
    }

    fn step(
        &mut self,
        runtime: &mut JsRuntime,
        dom: &mut Dom,
        want_value: bool,
    ) -> Result<Option<JsValue>, JsError> {
        // A step that throws leaves the iterator done, so the pattern's
        // IteratorClose must not call `return` on it (ECMA-262 7.4.6 IteratorStep).
        let result =
            match runtime.destructuring_iterator_step(dom, self.iterator, &self.next, want_value) {
                Ok(result) => result,
                Err(error) => {
                    self.done = true;
                    return Err(error);
                }
            };
        if result.is_none() {
            self.done = true;
        }
        Ok(result)
    }
}

/// Whether `statement` completes empty, so it leaves the value of the statements
/// before it as the completion value (ECMA-262 14.3.1.2, 14.3.3.2, 14.2.2 and
/// 14.4.2): every variable and class declaration, every function declaration
/// (15.2.6, B.3.2.3 included), and a block whose own statements all complete
/// empty.
/// Whether a statement list needs a block lexical environment because one of
/// its direct statements declares a lexical binding (ECMA-262 14.2.3). A block
/// with only expression/`var` statements has nothing to instantiate, so
/// entering it must not allocate an environment record on every loop iteration.
fn block_has_lexical_declarations(statements: &[Statement]) -> bool {
    statements.iter().any(|statement| {
        let statement = labelled_function(statement).unwrap_or(statement);
        match statement {
            Statement::Class { .. } | Statement::Function { .. } => true,
            Statement::Variable { kind, .. } | Statement::VariableList { kind, .. } => {
                *kind != VariableKind::Var
            }
            _ => false,
        }
    })
}

fn completes_empty(statement: &Statement) -> bool {
    match statement {
        Statement::Variable { .. }
        | Statement::VariableList { .. }
        | Statement::Class { .. }
        | Statement::Function { .. } => true,
        Statement::Block(statements) => statements.iter().all(completes_empty),
        _ => false,
    }
}

/// The name `SetFunctionName` gives a function defined under a property key
/// (ECMA-262 8.4.5): a symbol key contributes `[description]`, or the empty name
/// when the symbol has no description.
/// The array-index value of a numeric property key, when the number's
/// `ToString` is its canonical array index (an integer in
/// `0..2^32-1`). `-0` is `"0"`, and fractional or negative numbers are not
/// array indices.
fn number_as_array_index(value: &JsValue) -> Option<u32> {
    let JsValue::Number(number) = value else {
        return None;
    };
    if !number.is_finite() || *number < 0.0 || number.fract() != 0.0 || *number >= 4_294_967_295.0 {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the range check above proves an integer in the array-index range"
    )]
    Some(*number as u32)
}

/// The function name an object-literal key supplies: an ordinary key is its
/// property-key text, and a symbol key is `[description]` (or empty).
fn property_key_function_name(key: &str, symbol: Option<&JsSymbol>) -> String {
    match symbol {
        Some(symbol) => symbol
            .description()
            .map_or_else(String::new, |description| {
                format!("[{}]", description.to_key())
            }),
        None => key.to_owned(),
    }
}

/// Whether evaluating `expression` unnamed would observe the property name.
/// Only anonymous functions, arrows and classes consult `NamedEvaluation`;
/// everything else can skip building the name string.
fn expression_takes_property_name(expression: &Expr) -> bool {
    matches!(
        expression,
        Expr::Function { name: None, .. } | Expr::Arrow { .. } | Expr::Class { name: None, .. }
    )
}

/// ECMA-262 6.1.6.1.3 `Number::exponentiate`. A NaN exponent gives NaN, and so
/// does a base of ±1 raised to ±Infinity; `powf` answers 1 for both.
pub(super) fn number_exponentiate(base: f64, exponent: f64) -> f64 {
    if exponent.is_nan() || (base.abs() == 1.0 && exponent.is_infinite()) {
        return f64::NAN;
    }
    base.powf(exponent)
}

/// The wording a `TypeError` uses for a non-iterable source. The
/// specification's own text differs per type, and matching the common cases is
/// what a bundle's error handling keys on.
fn describe_source(value: &JsValue) -> String {
    match value {
        JsValue::Null => "null".to_owned(),
        JsValue::Undefined => "undefined".to_owned(),
        JsValue::Object(_) => "object".to_owned(),
        JsValue::Number(number) => format!("number {number}"),
        JsValue::BigInt(value) => format!("bigint {}", value.to_string_radix(10)),
        JsValue::Boolean(value) => format!("boolean {value}"),
        JsValue::Symbol(_) => "symbol".to_owned(),
        JsValue::String(text) => (text.clone()).to_lossy(),
    }
}

/// Declarations collected from one statement list before any binding exists.
struct DeclarationScan {
    lexical: BTreeMap<String, VariableKind>,
    vars: BTreeSet<String>,
    /// Indices into the scanned list of function declarations.
    functions: Vec<usize>,
    /// Annex B block-level function names, which become `var` bindings.
    hoisted: BTreeSet<String>,
}

impl JsRuntime {
    pub(super) fn evaluate_statements(
        &mut self,
        dom: &mut Dom,
        statements: &[Statement],
    ) -> Result<Completion, JsError> {
        let mut value = JsValue::Undefined;
        // Whether `value` is a real value yet, or still the empty completion.
        let mut has_value = false;
        // A top-level nested block can still have live values held by its
        // caller (an iterator record, for instance). Drop only temporary pins
        // created within this statement list, never its caller's roots.
        let statement_list_roots = self.transient_roots.len();
        let cleanup_temporary_roots = self.call_stack.is_empty();
        let result = (|| {
            for statement in statements {
                if cleanup_temporary_roots {
                    self.transient_roots.truncate(statement_list_roots);
                    self.pin_value(&value);
                }
                match self.evaluate_statement(dom, statement)? {
                    Completion::Normal(next) => {
                        if !completes_empty(statement) {
                            value = next;
                            has_value = true;
                        }
                    }
                    // StatementList: UpdateEmpty(s, sl). A break or continue with an
                    // empty value takes the value the list has reached.
                    Completion::Break(label, None) if has_value => {
                        return Ok(Completion::Break(label, Some(value)));
                    }
                    Completion::Continue(label, None) if has_value => {
                        return Ok(Completion::Continue(label, Some(value)));
                    }
                    abrupt @ (Completion::Return(_)
                    | Completion::TailCall
                    | Completion::Break(..)
                    | Completion::Continue(..)) => {
                        return Ok(abrupt);
                    }
                }
            }
            Ok(Completion::Normal(value))
        })();
        if cleanup_temporary_roots {
            self.transient_roots.truncate(statement_list_roots);
        }
        result
    }

    /// `FunctionDeclarationInstantiation` for the body (ECMA-262 10.2.11). With
    /// parameter expressions, the body's declarations get an environment of their
    /// own (step 28), so a closure in a default initializer does not see them. A
    /// body `var` that shares a parameter's name starts with that parameter's value.
    fn instantiate_function_body(
        &mut self,
        function: &UserFunction,
        parameters: &Environment,
    ) -> Result<(), JsError> {
        if !function.has_defaults {
            return self.instantiate_function_plan(function);
        }
        self.environment
            .push(Rc::new(RefCell::new(EnvironmentRecord {
                function_scope: true,
                ..EnvironmentRecord::default()
            })));
        self.instantiate_function_plan(function)?;
        let body = self
            .environment
            .last()
            .cloned()
            .expect("the body environment was pushed");
        let parameter_values: Vec<(types::BindingKey, JsValue)> = {
            let parameters = parameters.borrow();
            function
                .parameters
                .iter()
                .filter_map(|name| {
                    parameters
                        .bindings
                        .get(&**name)
                        .map(|binding| (name.clone(), binding.value.clone()))
                })
                .collect()
        };
        let mut body = body.borrow_mut();
        for (name, value) in parameter_values {
            if let Some(binding) = body.bindings.get_mut(&*name)
                && binding.kind == VariableKind::Var
                && matches!(binding.value, JsValue::Undefined)
            {
                binding.value = value;
            }
        }
        Ok(())
    }

    /// The declarations a statement list hoists, collected without creating
    /// any bindings. Shared by per-call instantiation and the
    /// [`ActivationPlan`] cached when a function is created.
    fn scan_declarations(statements: &[Statement]) -> Result<DeclarationScan, JsError> {
        let mut lexical = BTreeMap::new();
        let mut vars = BTreeSet::new();
        let mut functions = Vec::new();
        for (index, statement) in statements.iter().enumerate() {
            let statement = labelled_function(statement).unwrap_or(statement);
            match statement {
                Statement::Variable {
                    kind:
                        kind @ (VariableKind::Let
                        | VariableKind::Const
                        | VariableKind::Using
                        | VariableKind::AwaitUsing),
                    name,
                    ..
                } => {
                    if lexical.insert(name.clone(), *kind).is_some() {
                        return Err(JsError::syntax(
                            format!("binding {name:?} is declared more than once"),
                            0,
                        ));
                    }
                }
                Statement::Variable {
                    kind: VariableKind::Var,
                    name,
                    ..
                } => {
                    vars.insert(name.clone());
                }
                Statement::VariableList {
                    kind, declarations, ..
                } => {
                    for (target, _) in declarations {
                        for name in target.names() {
                            if *kind == VariableKind::Var {
                                vars.insert(name);
                            } else if lexical.insert(name.clone(), *kind).is_some() {
                                return Err(JsError::syntax(
                                    format!("binding {name:?} is declared more than once"),
                                    0,
                                ));
                            }
                        }
                    }
                }
                Statement::Function { name, .. } => {
                    vars.insert(name.clone());
                    functions.push(index);
                }
                Statement::Class { name, .. } => {
                    // A class declaration is a mutable `let`-style binding; only
                    // the inner name the class body sees is immutable.
                    if lexical.insert(name.clone(), VariableKind::Let).is_some() {
                        return Err(JsError::syntax(
                            format!("binding {name:?} is declared more than once"),
                            0,
                        ));
                    }
                }
                _ => collect_var_names(statement, &mut vars),
            }
        }
        if let Some(name) = lexical.keys().find(|name| vars.contains(*name)) {
            return Err(JsError::syntax(
                format!("binding {name:?} conflicts with a var declaration"),
                0,
            ));
        }
        // Annex B.3.2.1 and B.3.2.2: a block-level function the parser marked
        // also gets a var binding. Collected separately because a global script
        // filters them after the checks above.
        let mut hoisted = BTreeSet::new();
        for statement in statements {
            collect_hoisted_names(statement, &mut hoisted);
        }
        Ok(DeclarationScan {
            lexical,
            vars,
            functions,
            hoisted,
        })
    }

    /// Cache the body's hoisting plan when its declarations are valid. A
    /// declaration error leaves `None`, so the call path re-scans and reports
    /// it exactly as before.
    fn activation_plan(statements: &[Statement]) -> Option<ActivationPlan> {
        let scan = Self::scan_declarations(statements).ok()?;
        let mut vars = scan.vars;
        vars.extend(scan.hoisted);
        Some(ActivationPlan {
            lexical: scan
                .lexical
                .into_iter()
                .map(|(name, kind)| (Rc::from(name.as_str()), kind))
                .collect(),
            vars: vars
                .into_iter()
                .map(|name| Rc::from(name.as_str()))
                .collect(),
            functions: scan.functions,
            dead_after_return: std::cell::OnceCell::new(),
        })
    }

    /// Create the bindings and hoisted function objects of a function body
    /// from its cached plan. This is the hot path of a call.
    fn instantiate_function_plan(&mut self, function: &UserFunction) -> Result<(), JsError> {
        let Some(plan) = &function.activation else {
            return self.instantiate_statements(&function.body);
        };
        for (name, kind) in &plan.lexical {
            self.create_binding_owned(name.clone(), *kind, false, JsValue::Undefined)?;
        }
        for name in &plan.vars {
            self.create_binding_owned(name.clone(), VariableKind::Var, true, JsValue::Undefined)?;
        }
        for &index in &plan.functions {
            let Some(statement) = function.body.get(index) else {
                continue;
            };
            let statement = labelled_function(statement).unwrap_or(statement);
            let Statement::Function {
                name,
                parameters,
                body,
                kind,
                strict,
                source,
                ..
            } = statement
            else {
                continue;
            };
            let value = self.create_function(
                Some(binding_function_name(name)),
                parameters,
                body,
                *kind,
                *strict,
            )?;
            self.attach_function_source(&value, source);
            self.initialize_declared_binding(name, value, VariableKind::Var)?;
        }
        Ok(())
    }

    pub(super) fn instantiate_statements(
        &mut self,
        statements: &[Statement],
    ) -> Result<(), JsError> {
        let DeclarationScan {
            lexical,
            mut vars,
            functions,
            mut hoisted,
        } = Self::scan_declarations(statements)?;

        // GlobalDeclarationInstantiation steps 16 and 17 (ECMA-262 16.1.7): at the
        // top level of a script, a function or var that the global object cannot
        // take throws before any binding is created.
        if self.environment.is_empty() {
            // Check every name before creating any binding. A lexical name
            // can shadow a configurable global property, including a var
            // introduced by sloppy eval, but not another lexical declaration
            // or a restricted own global property (GlobalDeclarationInstantiation).
            let global = self.realm.global_object();
            for name in lexical.keys() {
                if self.global_lexical(name)
                    || self
                        .realm
                        .own_property(global, name)
                        .is_some_and(|property| !property.configurable)
                {
                    return Err(JsError::syntax(
                        format!("global binding {name:?} is already declared or restricted"),
                        0,
                    ));
                }
            }
            if let Some(name) = vars.iter().find(|name| self.global_lexical(name)) {
                return Err(JsError::syntax(
                    format!("global var {name:?} conflicts with a lexical declaration"),
                    0,
                ));
            }
            for &index in &functions {
                let Some(statement) = statements.get(index) else {
                    continue;
                };
                let statement = labelled_function(statement).unwrap_or(statement);
                let Statement::Function { name, .. } = statement else {
                    continue;
                };
                if !self.can_declare_global_function(name) {
                    return Err(JsError::type_error(format!(
                        "cannot declare the global function {name:?}"
                    )));
                }
            }
            if let Some(name) = vars.iter().find(|name| !self.can_declare_global_var(name)) {
                return Err(JsError::type_error(format!(
                    "cannot declare the global variable {name:?}"
                )));
            }
            hoisted.retain(|name| !self.global_lexical(name) && self.can_declare_global_var(name));
        }
        vars.extend(hoisted);
        for (name, kind) in lexical {
            self.create_binding(&name, kind, false, JsValue::Undefined)?;
        }
        for name in vars {
            self.create_binding(&name, VariableKind::Var, true, JsValue::Undefined)?;
        }
        for index in functions {
            let Some(statement) = statements.get(index) else {
                continue;
            };
            let statement = labelled_function(statement).unwrap_or(statement);
            let Statement::Function {
                name,
                parameters,
                body,
                kind,
                strict,
                source,
                ..
            } = statement
            else {
                continue;
            };
            let value = self.create_function(
                Some(binding_function_name(name)),
                parameters,
                body,
                *kind,
                *strict,
            )?;
            self.attach_function_source(&value, source);
            if self.environment.is_empty() {
                self.create_global_function_binding(name, value, false)?;
            } else {
                self.initialize_declared_binding(name, value, VariableKind::Var)?;
            }
        }
        Ok(())
    }

    pub(super) fn instantiate_block_lexicals<'a>(
        &mut self,
        statements: impl IntoIterator<Item = &'a Statement>,
    ) -> Result<(), JsError> {
        let mut declarations = BTreeMap::new();
        let mut function_names = BTreeSet::new();
        let mut functions = Vec::new();
        for statement in statements {
            let statement = labelled_function(statement).unwrap_or(statement);
            match statement {
                Statement::VariableList {
                    kind,
                    declarations: variables,
                    ..
                } => {
                    for (target, _) in variables {
                        for name in target.names() {
                            if *kind != VariableKind::Var
                                && declarations.insert(name.clone(), *kind).is_some()
                            {
                                return Err(JsError::syntax(
                                    format!("binding {name:?} is declared more than once"),
                                    0,
                                ));
                            }
                        }
                    }
                }
                Statement::Variable {
                    kind:
                        kind @ (VariableKind::Let
                        | VariableKind::Const
                        | VariableKind::Using
                        | VariableKind::AwaitUsing),
                    name,
                    ..
                } if declarations.insert(name.clone(), *kind).is_some() => {
                    return Err(JsError::syntax(
                        format!("binding {name:?} is declared more than once"),
                        0,
                    ));
                }
                Statement::Function {
                    name,
                    parameters,
                    body,
                    kind,
                    strict,
                    source,
                    ..
                } => {
                    // Sloppy code may repeat a block-level function declaration
                    // (Annex B.3.3.4); the last one wins, and the binding is shared.
                    // The binding is mutable: BlockDeclarationInstantiation creates it
                    // with CreateMutableBinding (ECMA-262 14.2.3).
                    if !function_names.contains(name)
                        && declarations
                            .insert(name.clone(), VariableKind::Let)
                            .is_some()
                    {
                        return Err(JsError::syntax(
                            format!("binding {name:?} is declared more than once"),
                            0,
                        ));
                    }
                    function_names.insert(name.clone());
                    functions.push((name, parameters, body, *kind, *strict, source));
                }
                Statement::Class { name, .. }
                    if declarations
                        .insert(name.clone(), VariableKind::Let)
                        .is_some() =>
                {
                    return Err(JsError::syntax(
                        format!("binding {name:?} is declared more than once"),
                        0,
                    ));
                }
                _ => {}
            }
        }
        for (name, kind) in declarations {
            self.create_binding(&name, kind, false, JsValue::Undefined)?;
        }
        for (name, parameters, body, kind, strict, source) in functions {
            let value = self.create_function(
                Some(binding_function_name(name)),
                parameters,
                body,
                kind,
                strict,
            )?;
            self.attach_function_source(&value, source);
            self.initialize_declared_binding(name, value, VariableKind::Var)?;
        }
        Ok(())
    }

    /// Records the source text of a function object created from `value`, so
    /// `Function.prototype.toString` can return it (ECMA-262 20.2.3.5).
    pub(super) fn attach_function_source(&mut self, value: &JsValue, source: &SourceSpan) {
        let JsValue::Object(object) = value else {
            return;
        };
        if let Some(ObjectHost::UserFunction(index) | ObjectHost::ArrowFunction(index)) =
            self.realm.host(*object)
            && let Some(function) = self.functions.get_mut(index)
        {
            Rc::make_mut(function).source = Some(source.clone());
        }
    }

    pub(super) fn create_user_function(
        &mut self,
        parameters: &[String],
        body: &crate::parser::FunctionBody,
        kind: FunctionKind,
        strict: bool,
    ) -> Result<JsValue, JsError> {
        self.create_function(None, parameters, body, kind, strict)
    }

    pub(super) fn create_arrow_function(
        &mut self,
        name: Option<&str>,
        parameters: &[String],
        body: &crate::parser::FunctionBody,
        is_async: bool,
        strict: bool,
    ) -> Result<JsValue, JsError> {
        // Arrows inherit `super` and `this` lexically from the function they
        // execute inside, so they carry that class's metadata and bind no
        // `this` of their own.
        let class = self
            .class_frames
            .last()
            .and_then(|frame| frame.function.clone());
        self.create_function_meta(
            name,
            parameters,
            body,
            FunctionFlags {
                arrow: true,
                strict,
                class,
                kind: FunctionKind::new(is_async, false),
                method: false,
            },
        )
    }

    pub(super) fn create_function(
        &mut self,
        name: Option<&str>,
        parameters: &[String],
        body: &crate::parser::FunctionBody,
        kind: FunctionKind,
        strict: bool,
    ) -> Result<JsValue, JsError> {
        self.create_function_meta(
            name,
            parameters,
            body,
            FunctionFlags {
                arrow: false,
                strict,
                class: None,
                kind,
                method: false,
            },
        )
    }

    /// An object-literal method or accessor (ECMA-262 15.4.4): created like a
    /// function, but without the own `caller` and `arguments` a plain sloppy
    /// function carries.
    pub(super) fn create_method(
        &mut self,
        name: Option<&str>,
        parameters: &[String],
        body: &crate::parser::FunctionBody,
        kind: FunctionKind,
        strict: bool,
    ) -> Result<JsValue, JsError> {
        self.create_function_meta(
            name,
            parameters,
            body,
            FunctionFlags {
                arrow: false,
                strict,
                class: None,
                kind,
                method: true,
            },
        )
    }

    pub(super) fn create_function_meta(
        &mut self,
        name: Option<&str>,
        parameters: &[String],
        body: &crate::parser::FunctionBody,
        flags: FunctionFlags,
    ) -> Result<JsValue, JsError> {
        let FunctionFlags {
            arrow,
            strict,
            class,
            kind,
            method,
        } = flags;
        let class_is_none = class.is_none();
        let defer_prototype = !arrow && class_is_none && kind == FunctionKind::Normal && !method;
        self.ensure_heap_capacity(if arrow || defer_prototype { 1 } else { 2 })?;
        let uses_arguments = !arrow && body_observes_arguments(body);
        let (body, mut default_map, mut pattern_map) = Self::extract_parameter_markers(body);
        // The body's hoisting data is a pure function of the immutable AST, so
        // compute it once. Each call then creates the same bindings without
        // re-scanning the body or rebuilding declaration maps.
        let activation = Self::activation_plan(&body);
        let (parameters, length, rest) = Self::binding_parameters(parameters);
        let parameters: Rc<[types::BindingKey]> = parameters.into();
        let arguments_plan = types::ArgumentsPlan::new(parameters.clone());
        let has_defaults = !default_map.is_empty();
        let has_patterns = !pattern_map.is_empty();
        // An ordinary parameter list needs no per-position table at all; only
        // the exceptional function pays for the two vectors.
        let (defaults, patterns) = if has_defaults || has_patterns {
            let defaults: Vec<Option<Expr>> = (0..parameters.len())
                .map(|index| default_map.remove(&index))
                .collect();
            let patterns: Vec<Option<Statement>> = (0..parameters.len())
                .map(|index| pattern_map.remove(&index))
                .collect();
            (defaults, patterns)
        } else {
            (Vec::new(), Vec::new())
        };
        let simple_parameters = !rest && !has_defaults && !has_patterns;
        let has_disposables = activation
            .as_ref()
            .is_none_or(|plan| plan.lexical.iter().any(|(_, kind)| kind.is_disposable()));
        let private_scope = self
            .class_frames
            .last()
            .and_then(|frame| frame.private_scope.clone());
        // An arrow has no function context of its own: it keeps the one of the
        // code it is created in. A non-arrow function derives its own at each call.
        let this_context = if arrow {
            self.class_frames
                .last()
                .map(|frame| frame.this_context)
                .unwrap_or_default()
        } else {
            ThisContext::default()
        };
        let function_index = self.functions.insert(Rc::new(UserFunction {
            name: name.map(str::to_owned),
            parameters,
            arguments_plan,
            defaults,
            patterns,
            body,
            captured_environment: Rc::from(self.environment.as_slice()),
            lexical_new_target: match (arrow, self.new_target_stack.last()) {
                (true, Some(JsValue::Object(id))) => Some(*id),
                _ => None,
            },
            arrow,
            strict,
            class,
            private_scope,
            rest,
            simple_parameters,
            has_defaults,
            has_disposables,
            kind,
            uses_arguments,
            this_context,
            source: None,
            source_name: self.script_filename.clone(),
            activation,
            numeric_vm: std::cell::OnceCell::new(),
        }));
        // Spec: the `name` of an anonymous function in progress is the empty
        // string (anonymous arrows included); `length` counts parameters
        // before the first default initializer, excluding the rest parameter.
        let name = name.unwrap_or("");
        let sloppy_plain = !arrow && !strict && class_is_none && !kind.is_coroutine() && !method;
        let function = if arrow {
            self.realm
                .arrow_function(function_index, name, length, kind)
        } else if defer_prototype {
            self.realm.ordinary_function(function_index, name, length)
        } else {
            self.realm
                .user_function(function_index, name, length, kind, method)
        };
        // A sloppy ordinary function carries its own `caller` and `arguments`
        // (both null, non-writable and non-configurable), so reading them does
        // not reach the poisoned accessors that `Function.prototype` inherits
        // (ECMA-262 10.2.4 applies to strict functions only).
        if sloppy_plain {
            for key in ["caller", "arguments"] {
                self.realm.define_property(
                    function,
                    key,
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::Null,
                        writable: false,
                        enumerable: false,
                        configurable: false,
                    },
                );
            }
        }
        Ok(JsValue::Object(function))
    }

    /// Strip the parser's default/rest parameter markers into plain binding
    /// names and derive the spec `length`: the parameter count before the
    /// first default initializer, with the rest parameter excluded. The
    /// `\0`-prefixed arrow destructuring temporaries pass through untouched.
    /// Names are converted to shared [`types::BindingKey`]s once per function
    /// so each call binds its parameters without allocating key strings.
    fn binding_parameters(parameters: &[String]) -> (Vec<types::BindingKey>, usize, bool) {
        let mut names = Vec::with_capacity(parameters.len());
        let mut length = 0_usize;
        let mut counting = true;
        let mut rest = false;
        for parameter in parameters {
            if let Some(binding) = parameter.strip_prefix(PARAMETER_REST_MARKER) {
                names.push(Rc::from(binding));
                counting = false;
                rest = true;
            } else if let Some(binding) = parameter.strip_prefix(PARAMETER_DEFAULT_MARKER) {
                names.push(Rc::from(binding));
                counting = false;
            } else {
                names.push(Rc::from(parameter.as_str()));
                if counting {
                    length += 1;
                }
            }
        }
        (names, length, rest)
    }

    /// Remove the parser's [`Statement::ParameterDefault`] and
    /// [`Statement::ParameterPattern`] markers from a function body and return
    /// them keyed by parameter position. The parser prepends them ahead of the
    /// body; the evaluator never sees them as ordinary statements. A pattern
    /// comes back as the `var` declaration it lowers to.
    fn extract_parameter_markers(
        body: &crate::parser::FunctionBody,
    ) -> (
        crate::parser::FunctionBody,
        BTreeMap<usize, Expr>,
        BTreeMap<usize, Statement>,
    ) {
        // Most functions have no synthetic parameter statements. Sharing
        // the parsed body avoids copying a complete nested AST on each
        // closure creation. Bindings and activation state remain per closure.
        if !body.iter().any(|statement| {
            matches!(
                statement,
                Statement::ParameterDefault { .. } | Statement::ParameterPattern { .. }
            )
        }) {
            return (
                std::sync::Arc::clone(body),
                BTreeMap::new(),
                BTreeMap::new(),
            );
        }
        let mut defaults = BTreeMap::new();
        let mut patterns = BTreeMap::new();
        let mut statements = Vec::with_capacity(body.len());
        for statement in body.iter() {
            match statement {
                Statement::ParameterDefault { index, value, .. } => {
                    defaults.insert(*index, value.clone());
                }
                Statement::ParameterPattern {
                    index,
                    declarations,
                    offset,
                } => {
                    patterns.insert(
                        *index,
                        Statement::VariableList {
                            kind: VariableKind::Var,
                            declarations: declarations.clone(),
                            offset: *offset,
                        },
                    );
                }
                statement => statements.push(statement.clone()),
            }
        }
        (statements.into(), defaults, patterns)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "statement dispatch mirrors the AST one-to-one"
    )]
    pub(super) fn evaluate_statement(
        &mut self,
        dom: &mut Dom,
        statement: &Statement,
    ) -> Result<Completion, JsError> {
        if let Some(offset) = statement_offset(statement) {
            self.last_statement_offset = offset;
        }
        self.consume_step()?;
        let result = self.evaluate_statement_dispatched(dom, statement);
        if let Err(error) = &result
            && error.offset().is_none()
            && let Some(offset) = statement_offset(statement)
        {
            return Err(error.clone().at_offset(offset));
        }
        result
    }

    fn evaluate_statement_dispatched(
        &mut self,
        dom: &mut Dom,
        statement: &Statement,
    ) -> Result<Completion, JsError> {
        if Self::statement_trace_enabled() {
            let rendered = format!("{statement:?}");
            let truncated: String = rendered.chars().take(1400).collect();
            eprintln!("[stmt depth={}] {truncated}", self.calls_active);
        }
        // Cheap depth probe independent of Debug formatting.
        if Self::depth_trace_enabled() {
            eprintln!("[d={}]", self.calls_active);
        }
        if self.calls_active == 30 && Self::depth_trace_enabled() {
            eprintln!("{}", std::backtrace::Backtrace::force_capture());
        }
        match statement {
            Statement::Variable {
                kind, name, value, ..
            } => {
                if *kind == VariableKind::Var && value.is_none() {
                    return Ok(Completion::Normal(JsValue::Undefined));
                }
                let value = match value {
                    Some(expression) => self.evaluate_named(dom, expression, name)?,
                    None => JsValue::Undefined,
                };
                self.initialize_binding(dom, name, value.clone(), *kind)?;
                Ok(Completion::Normal(value))
            }
            Statement::VariableList {
                kind, declarations, ..
            } => {
                let mut value = JsValue::Undefined;
                for (target, expression) in declarations {
                    if let Some(expression) = expression {
                        value = match target {
                            BindingTarget::Name(name) => {
                                self.evaluate_named(dom, expression, name)?
                            }
                            BindingTarget::Pattern(_) => self.evaluate(dom, expression)?,
                        };
                        match target {
                            BindingTarget::Name(name) => {
                                self.initialize_binding(dom, name, value.clone(), *kind)?;
                            }
                            BindingTarget::Pattern(pattern) => {
                                self.initialize_binding_pattern(
                                    dom,
                                    pattern,
                                    value.clone(),
                                    *kind,
                                )?;
                            }
                        }
                    } else if *kind == VariableKind::Let
                        && let BindingTarget::Name(name) = target
                    {
                        self.initialize_binding(dom, name, JsValue::Undefined, *kind)?;
                    }
                }
                Ok(Completion::Normal(value))
            }
            Statement::Function {
                name, annex_b_var, ..
            } => {
                // A function declaration evaluates to an empty completion
                // (ECMA-262 15.2.6). Annex B.3.2: a block-level declaration that
                // instantiation gave a var binding copies its value there.
                if *annex_b_var && self.annex_b_copies(name) {
                    let function = self.lookup_binding(dom, name)?;
                    let scope = self.variable_scope_depth();
                    self.write_resolved_binding(dom, scope, name, function)?;
                }
                Ok(Completion::Normal(JsValue::Undefined))
            }
            Statement::Class {
                name,
                super_class,
                elements,
                source,
                ..
            } => {
                let value =
                    self.evaluate_class(dom, Some(name), super_class.as_deref(), elements)?;
                self.attach_function_source(&value, source);
                self.initialize_binding(dom, name, value.clone(), VariableKind::Let)?;
                Ok(Completion::Normal(value))
            }
            Statement::Return(value) => {
                if let Some(expression) = value
                    && self.tail_position_allowed()
                {
                    return self.evaluate_tail_expression(dom, expression);
                }
                let value = match value {
                    Some(expression) => self.evaluate(dom, expression)?,
                    None => JsValue::Undefined,
                };
                Ok(Completion::Return(value))
            }
            Statement::Throw(expression) => {
                let value = self.evaluate(dom, expression)?;
                // A thrown object with a string `message` (an Error subclass
                // or a user exception) reports that message, not
                // "[object Object]", as a browser's uncaught-error line does.
                let object_message = match &value {
                    JsValue::Object(object) => match self.realm.get_property(*object, "message") {
                        Some(JsValue::String(message)) => Some(message),
                        _ => None,
                    },
                    _ => None,
                };
                // Thrown Error instances surface as "Name: message" (what a
                // real engine prints), not "[object Object]".
                let mut error = match value {
                    JsValue::Object(object)
                        if self.realm.get_property(object, "toString").is_some_and(
                            |inherited_to_string| {
                                matches!(
                                    inherited_to_string,
                                    JsValue::Object(to_string_fn)
                                        if self.realm.host(to_string_fn)
                                            == Some(ObjectHost::NativeFunction(
                                                NativeFunction::ErrorPrototypeToString
                                            ))
                                )
                            },
                        ) =>
                    {
                        match self.error_to_string(dom, object) {
                            Ok(text) => {
                                JsError::thrown_with_message(value, text.to_js_string().to_lossy())
                            }
                            Err(_) => JsError::thrown(value),
                        }
                    }
                    value => match object_message {
                        Some(message) => JsError::thrown_with_message(value, message.to_lossy()),
                        None => JsError::thrown(value),
                    },
                };
                if let Some(offset) = expr_offset(expression) {
                    error = error.at_offset(offset);
                }
                Err(error)
            }
            Statement::Try {
                body,
                catch,
                finally,
                ..
            } => self.evaluate_try_statement(dom, body, catch.as_ref(), finally.as_deref()),
            Statement::If {
                condition,
                consequent,
                alternate,
                ..
            } => {
                // An `if` is UpdateEmpty(stmtCompletion, undefined) (ECMA-262 14.6.2):
                // a break or continue that leaves its clause empty carries undefined.
                let completion = if self.evaluate(dom, condition)?.is_truthy() {
                    self.evaluate_statement(dom, consequent)?
                } else if let Some(alternate) = alternate {
                    self.evaluate_statement(dom, alternate)?
                } else {
                    return Ok(Completion::Normal(JsValue::Undefined));
                };
                Ok(match completion {
                    Completion::Break(label, None) => {
                        Completion::Break(label, Some(JsValue::Undefined))
                    }
                    Completion::Continue(label, None) => {
                        Completion::Continue(label, Some(JsValue::Undefined))
                    }
                    other => other,
                })
            }
            Statement::Switch {
                expression, cases, ..
            } => self.evaluate_switch_statement(dom, expression, cases),
            Statement::While {
                condition, body, ..
            } => {
                let own_labels = std::mem::take(&mut self.pending_loop_labels);
                let mut value = JsValue::Undefined;
                loop {
                    self.consume_step()?;
                    if !self.evaluate(dom, condition)?.is_truthy() {
                        break;
                    }
                    match own_loop_completion(&own_labels, self.evaluate_statement(dom, body)?) {
                        Completion::Normal(next) => value = next,
                        Completion::Continue(None, carried) => take_carried(&mut value, carried),
                        Completion::Break(None, carried) => {
                            take_carried(&mut value, carried);
                            break;
                        }
                        returned @ (Completion::Return(_) | Completion::TailCall) => {
                            return Ok(returned);
                        }
                        labeled @ (Completion::Break(Some(_), _)
                        | Completion::Continue(Some(_), _)) => {
                            return Ok(update_empty(labeled, &value));
                        }
                    }
                }
                Ok(Completion::Normal(value))
            }
            Statement::DoWhile {
                condition, body, ..
            } => {
                let own_labels = std::mem::take(&mut self.pending_loop_labels);
                let mut value = JsValue::Undefined;
                loop {
                    self.consume_step()?;
                    match own_loop_completion(&own_labels, self.evaluate_statement(dom, body)?) {
                        Completion::Normal(next) => value = next,
                        Completion::Continue(None, carried) => take_carried(&mut value, carried),
                        Completion::Break(None, carried) => {
                            take_carried(&mut value, carried);
                            break;
                        }
                        returned @ (Completion::Return(_) | Completion::TailCall) => {
                            return Ok(returned);
                        }
                        labeled @ (Completion::Break(Some(_), _)
                        | Completion::Continue(Some(_), _)) => {
                            return Ok(update_empty(labeled, &value));
                        }
                    }
                    if !self.evaluate(dom, condition)?.is_truthy() {
                        break;
                    }
                }
                Ok(Completion::Normal(value))
            }
            Statement::For {
                initializer,
                condition,
                update,
                body,
                ..
            } => self.evaluate_for_statement(
                dom,
                initializer.as_deref(),
                condition.as_ref(),
                update.as_ref(),
                body,
            ),
            Statement::ForIn {
                kind,
                name,
                head_tdz,
                head_assignment,
                iterable,
                body,
                ..
            } => self.evaluate_for_in_statement(
                dom,
                *kind,
                name,
                head_tdz,
                head_assignment.as_deref(),
                iterable,
                body,
            ),
            // `for await` suspends, so it runs in a coroutine. Only module
            // bodies reach this evaluator, and they have no coroutine to run in.
            Statement::ForOf {
                is_await: true,
                offset,
                ..
            } => Err(JsError::syntax(
                "`for await` outside an async function is not supported yet",
                *offset,
            )),
            Statement::ForOf {
                kind,
                name,
                head_tdz,
                head_assignment,
                iterable,
                body,
                ..
            } => self.without_tail_position(|runtime| {
                runtime.evaluate_for_of_statement(
                    dom,
                    *kind,
                    name,
                    head_tdz,
                    head_assignment.as_deref(),
                    iterable,
                    body,
                )
            }),
            Statement::ForInExpr {
                target,
                iterable,
                body,
                ..
            } => self.evaluate_for_in_expr_statement(dom, target, iterable, body),
            // Labels bind `break label` / `continue label` to this statement;
            // unlabeled control flow binds to the nearest enclosing loop.
            Statement::Labeled { label, body, .. } => {
                // A label in front of a loop (or of another label) belongs to
                // that loop, which needs it to recognise `continue label`.
                if matches!(
                    body.as_ref(),
                    Statement::While { .. }
                        | Statement::DoWhile { .. }
                        | Statement::For { .. }
                        | Statement::ForIn { .. }
                        | Statement::ForOf { .. }
                        | Statement::ForInExpr { .. }
                        | Statement::Labeled { .. }
                ) {
                    self.pending_loop_labels.push(label.clone());
                } else {
                    self.pending_loop_labels.clear();
                }
                match self.evaluate_statement(dom, body)? {
                    // A labelled break ends the statement with the value it carries.
                    Completion::Break(Some(target), carried) if *target == *label => {
                        Ok(Completion::Normal(carried.unwrap_or(JsValue::Undefined)))
                    }
                    Completion::Continue(Some(target), _) if *target == *label => {
                        Ok(Completion::Normal(JsValue::Undefined))
                    }
                    other => Ok(other),
                }
            }
            Statement::Break(label) => Ok(Completion::Break(label.clone(), None)),
            Statement::Continue(label) => Ok(Completion::Continue(label.clone(), None)),
            Statement::Block(statements) => self.evaluate_scoped_statements(dom, statements),
            Statement::With { object, body, .. } => self.evaluate_with_statement(dom, object, body),
            Statement::Expression(expression) => {
                self.evaluate(dom, expression).map(Completion::Normal)
            }
            // Parameter defaults are consumed while binding a call's
            // parameters; reaching one here means it was not extracted.
            Statement::ParameterDefault { .. } | Statement::ParameterPattern { .. } => {
                Ok(Completion::Normal(JsValue::Undefined))
            }
        }
    }

    pub(super) fn evaluate_switch_statement(
        &mut self,
        dom: &mut Dom,
        expression: &Expr,
        cases: &[(Vec<Expr>, Vec<Statement>)],
    ) -> Result<Completion, JsError> {
        let discriminant = self.evaluate(dom, expression)?;
        // The case block is one lexical scope shared by every clause (ECMA-262
        // 14.12.4): its declarations are instantiated before any clause runs.
        self.environment
            .push(Rc::new(RefCell::new(EnvironmentRecord::default())));
        let result = self
            .instantiate_block_lexicals(cases.iter().flat_map(|(_, statements)| statements))
            .and_then(|()| self.run_case_clauses(dom, &discriminant, cases));
        self.environment.pop();
        result
    }

    /// `CaseBlockEvaluation` (ECMA-262 14.12.4): the tests of the non-default
    /// clauses run in source order, and the first match starts execution there.
    /// With no match, execution starts at the default clause, if any, and falls
    /// through to the clauses after it.
    fn run_case_clauses(
        &mut self,
        dom: &mut Dom,
        discriminant: &JsValue,
        cases: &[(Vec<Expr>, Vec<Statement>)],
    ) -> Result<Completion, JsError> {
        let mut start = None;
        'search: for (index, (tests, _)) in cases.iter().enumerate() {
            for test in tests {
                if strict_equal(discriminant, &self.evaluate(dom, test)?) {
                    start = Some(index);
                    break 'search;
                }
            }
        }
        let start = start.or_else(|| cases.iter().position(|(tests, _)| tests.is_empty()));
        let Some(start) = start else {
            return Ok(Completion::Normal(JsValue::Undefined));
        };
        // CaseBlockEvaluation (ECMA-262 14.12.4): V starts undefined, and a clause
        // that completes empty leaves it as it is. An abrupt completion takes V
        // through UpdateEmpty, and a `break` ends the switch with that value.
        let mut value = JsValue::Undefined;
        for (_, statements) in &cases[start..] {
            match self.evaluate_statements(dom, statements)? {
                Completion::Normal(next) => {
                    if !statements.iter().all(completes_empty) {
                        value = next;
                    }
                }
                Completion::Break(None, carried) => {
                    return Ok(Completion::Normal(carried.unwrap_or(value)));
                }
                abrupt @ (Completion::Break(Some(_), _) | Completion::Continue(..)) => {
                    return Ok(update_empty(abrupt, &value));
                }
                returned @ (Completion::Return(_) | Completion::TailCall) => return Ok(returned),
            }
        }
        Ok(Completion::Normal(value))
    }

    pub(super) fn evaluate_for_statement(
        &mut self,
        dom: &mut Dom,
        initializer: Option<&Statement>,
        condition: Option<&Expr>,
        update: Option<&Expr>,
        body: &Statement,
    ) -> Result<Completion, JsError> {
        let own_labels = std::mem::take(&mut self.pending_loop_labels);
        // `for (let …;;)` gives every iteration its own copy of the loop
        // variables (ECMA-262 §14.7.4.4 CreatePerIterationEnvironment), which
        // is what lets closures made in an iteration keep that iteration's value.
        let per_iteration_bindings = matches!(
            initializer,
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
        let lexical_for_scope = per_iteration_bindings
            || matches!(
                initializer,
                Some(
                    Statement::Variable { kind, .. } | Statement::VariableList { kind, .. }
                ) if *kind != VariableKind::Var
            );
        let scope = lexical_for_scope.then(|| Rc::new(RefCell::new(EnvironmentRecord::default())));
        if let Some(scope) = &scope {
            self.environment.push(Rc::clone(scope));
        }
        let result = (|| {
            if let Some(initializer) = initializer {
                // Lexical loop variables live in the loop's own scope. `var`
                // ones were hoisted to the function (or the global scope)
                // before the statement ran, so there is nothing to create.
                match initializer {
                    Statement::Variable { kind, name, .. } if *kind != VariableKind::Var => {
                        self.create_binding(name, *kind, false, JsValue::Undefined)?;
                    }
                    Statement::VariableList {
                        kind, declarations, ..
                    } if *kind != VariableKind::Var => {
                        for (target, _) in declarations {
                            for name in target.names() {
                                self.create_binding(&name, *kind, false, JsValue::Undefined)?;
                            }
                        }
                    }
                    _ => {}
                }
                match self.evaluate_statement(dom, initializer)? {
                    Completion::Normal(_) => {}
                    abrupt => return Ok(abrupt),
                }
            }
            let mut value = JsValue::Undefined;
            loop {
                self.consume_step()?;
                if let Some(condition) = condition
                    && !self.evaluate(dom, condition)?.is_truthy()
                {
                    break;
                }
                match own_loop_completion(&own_labels, self.evaluate_statement(dom, body)?) {
                    Completion::Normal(next) => value = next,
                    Completion::Continue(None, carried) => take_carried(&mut value, carried),
                    Completion::Break(None, carried) => {
                        take_carried(&mut value, carried);
                        break;
                    }
                    returned @ (Completion::Return(_) | Completion::TailCall) => {
                        return Ok(returned);
                    }
                    labeled
                    @ (Completion::Break(Some(_), _) | Completion::Continue(Some(_), _)) => {
                        return Ok(update_empty(labeled, &value));
                    }
                }
                if per_iteration_bindings && let Some(top) = self.environment.last() {
                    let copy = EnvironmentRecord {
                        bindings: top.borrow().bindings.clone(),
                        ..EnvironmentRecord::default()
                    };
                    let last = self.environment.len() - 1;
                    self.environment[last] = Rc::new(RefCell::new(copy));
                }
                if let Some(update) = update {
                    self.evaluate(dom, update)?;
                }
            }
            Ok(Completion::Normal(value))
        })();
        // The loop's own resources are disposed once the loop is left.
        if let Some(scope) = &scope {
            let result = self.dispose_scope(dom, scope, result);
            self.environment.pop();
            result
        } else {
            result
        }
    }

    /// ECMA-262 ForIn/OfHeadEvaluation: lexical `BoundNames` are in a distinct
    /// uninitialized environment only while evaluating the RHS expression.
    /// A closure made there retains that environment after the loop enters
    /// new iteration bindings. Iterator/property retrieval happens afterwards.
    fn evaluate_for_head(
        &mut self,
        dom: &mut Dom,
        names: &[String],
        iterable: &Expr,
    ) -> Result<JsValue, JsError> {
        if names.is_empty() {
            return self.evaluate(dom, iterable);
        }
        let environment = Rc::new(RefCell::new(EnvironmentRecord::default()));
        for name in names {
            environment.borrow_mut().bindings.insert(
                Rc::from(name.as_str()),
                Binding {
                    value: JsValue::Undefined,
                    mutable: true,
                    initialized: false,
                    kind: VariableKind::Let,
                },
            );
        }
        self.environment.push(environment);
        let result = self.evaluate(dom, iterable);
        self.environment.pop();
        result
    }

    fn evaluate_loop_body(
        &mut self,
        dom: &mut Dom,
        assignment: Option<&Expr>,
        body: &Statement,
    ) -> Result<Completion, JsError> {
        if let Some(assignment) = assignment {
            // The head assignment has no StatementList completion value.
            self.evaluate(dom, assignment)?;
        }
        self.evaluate_statement(dom, body)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the loop AST keeps head and body semantics separate"
    )]
    pub(super) fn evaluate_for_in_statement(
        &mut self,
        dom: &mut Dom,
        kind: VariableKind,
        name: &str,
        head_tdz: &[String],
        head_assignment: Option<&Expr>,
        iterable: &Expr,
        body: &Statement,
    ) -> Result<Completion, JsError> {
        let own_labels = std::mem::take(&mut self.pending_loop_labels);
        let iterable = self.evaluate_for_head(dom, head_tdz, iterable)?;
        let mut cursor = self.create_for_in_cursor(&iterable)?;
        let pinned = self.transient_roots.len();
        if let Some(object) = cursor.current {
            self.transient_roots.push(object);
        }
        let result = (|| {
            let mut value = JsValue::Undefined;
            if kind == VariableKind::Var {
                self.create_binding(name, kind, true, JsValue::Undefined)?;
            }
            loop {
                let iteration_roots = self.transient_roots.len();
                self.pin_value(&value);
                let Some(property) = self.next_for_in_property(dom, &mut cursor)? else {
                    break;
                };
                // The current prototype can change between two keys. The body
                // may GC, so keep the current iterator receiver rooted.
                self.transient_roots[pinned] = cursor.current.expect("a yielded key has an object");
                let iteration_environment = if kind == VariableKind::Var {
                    None
                } else {
                    let environment = Rc::new(RefCell::new(EnvironmentRecord::default()));
                    environment.borrow_mut().bindings.insert(
                        Rc::from(name),
                        Binding {
                            value: JsValue::String(crate::utf16::JsString::from_key(&property)),
                            mutable: !kind.is_immutable(),
                            initialized: true,
                            kind,
                        },
                    );
                    self.environment.push(Rc::clone(&environment));
                    Some(environment)
                };
                if kind == VariableKind::Var {
                    self.assign_binding(
                        dom,
                        name,
                        JsValue::String(crate::utf16::JsString::from_key(&property)),
                    )?;
                }
                let completion = self.evaluate_loop_body(dom, head_assignment, body);
                if iteration_environment.is_some() {
                    self.environment.pop();
                }
                match own_loop_completion(&own_labels, completion?) {
                    Completion::Normal(next) => value = next,
                    Completion::Continue(None, carried) => take_carried(&mut value, carried),
                    Completion::Break(None, carried) => {
                        take_carried(&mut value, carried);
                        break;
                    }
                    returned @ (Completion::Return(_) | Completion::TailCall) => {
                        return Ok(returned);
                    }
                    labeled
                    @ (Completion::Break(Some(_), _) | Completion::Continue(Some(_), _)) => {
                        return Ok(update_empty(labeled, &value));
                    }
                }
                self.transient_roots.truncate(iteration_roots);
            }
            Ok(Completion::Normal(value))
        })();
        self.transient_roots.truncate(pinned);
        result
    }

    /// `for (target in iterable)` with an assignment target instead of a
    /// declared binding.
    pub(super) fn evaluate_for_in_expr_statement(
        &mut self,
        dom: &mut Dom,
        target: &Expr,
        iterable: &Expr,
        body: &Statement,
    ) -> Result<Completion, JsError> {
        let own_labels = std::mem::take(&mut self.pending_loop_labels);
        let iterable = self.evaluate(dom, iterable)?;
        let mut cursor = self.create_for_in_cursor(&iterable)?;
        let pinned = self.transient_roots.len();
        if let Some(object) = cursor.current {
            self.transient_roots.push(object);
        }
        let result = (|| {
            let mut value = JsValue::Undefined;
            loop {
                let iteration_roots = self.transient_roots.len();
                self.pin_value(&value);
                let Some(property) = self.next_for_in_property(dom, &mut cursor)? else {
                    break;
                };
                // The current prototype can change between two keys. The body
                // may GC, so keep the current iterator receiver rooted.
                self.transient_roots[pinned] = cursor.current.expect("a yielded key has an object");
                let reference = self.resolve_assignment_reference(dom, target)?;
                self.write_assignment_reference(
                    dom,
                    &reference,
                    JsValue::String(crate::utf16::JsString::from_key(&property)),
                )?;
                match own_loop_completion(&own_labels, self.evaluate_statement(dom, body)?) {
                    Completion::Normal(next) => value = next,
                    Completion::Continue(None, carried) => take_carried(&mut value, carried),
                    Completion::Break(None, carried) => {
                        take_carried(&mut value, carried);
                        break;
                    }
                    returned @ (Completion::Return(_) | Completion::TailCall) => {
                        return Ok(returned);
                    }
                    labeled
                    @ (Completion::Break(Some(_), _) | Completion::Continue(Some(_), _)) => {
                        return Ok(update_empty(labeled, &value));
                    }
                }
                self.transient_roots.truncate(iteration_roots);
            }
            Ok(Completion::Normal(value))
        })();
        self.transient_roots.truncate(pinned);
        result
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the loop AST keeps head and body semantics separate"
    )]
    pub(super) fn evaluate_for_of_statement(
        &mut self,
        dom: &mut Dom,
        kind: VariableKind,
        name: &str,
        head_tdz: &[String],
        head_assignment: Option<&Expr>,
        iterable: &Expr,
        body: &Statement,
    ) -> Result<Completion, JsError> {
        let own_labels = std::mem::take(&mut self.pending_loop_labels);
        let iterable = self.evaluate_for_head(dom, head_tdz, iterable)?;
        let pinned = self.transient_roots.len();
        // Hold only the iterator record and the current value. Snapshotting an
        // Array ignores observable getters, mutation, @@iterator and return().
        self.pin_value(&iterable);
        let result = (|| {
            let Some((iterator, next)) = self.get_iterator(dom, &iterable)? else {
                return Err(JsError::type_error(
                    "the value is not iterable (no @@iterator method)",
                ));
            };
            self.transient_roots.extend([iterator, next]);
            if kind == VariableKind::Var {
                self.create_binding(name, kind, true, JsValue::Undefined)?;
            }
            let mut value = JsValue::Undefined;
            loop {
                let iteration_roots = self.transient_roots.len();
                self.pin_value(&value);
                self.consume_step()?;
                let Some(item) = self.iterator_next(dom, iterator, next)? else {
                    self.transient_roots.truncate(iteration_roots);
                    break;
                };
                // A getter can return a freshly allocated object; pin it through
                // binding initialization, the body and IteratorClose.
                self.pin_value(&item);
                let iteration_environment = if kind == VariableKind::Var {
                    None
                } else {
                    let environment = Rc::new(RefCell::new(EnvironmentRecord::default()));
                    environment.borrow_mut().bindings.insert(
                        Rc::from(name),
                        Binding {
                            value: item.clone(),
                            mutable: !kind.is_immutable(),
                            initialized: true,
                            kind,
                        },
                    );
                    self.environment.push(Rc::clone(&environment));
                    Some(environment)
                };
                let completion = match &iteration_environment {
                    // Each iteration's `using` value is disposed when the iteration ends.
                    Some(environment) => {
                        let declared = if kind.is_disposable() {
                            self.add_disposable_resource(dom, environment, item, kind)
                        } else {
                            Ok(())
                        };
                        let completion = declared
                            .and_then(|()| self.evaluate_loop_body(dom, head_assignment, body));
                        self.dispose_scope(dom, environment, completion)
                    }
                    None => self
                        .assign_binding(dom, name, item)
                        .and_then(|()| self.evaluate_loop_body(dom, head_assignment, body)),
                };
                if iteration_environment.is_some() {
                    self.environment.pop();
                }
                let completion =
                    completion.map(|completion| own_loop_completion(&own_labels, completion));
                match completion {
                    Err(error) => {
                        // The original error wins over anything `return()` throws.
                        if let Some(thrown) = error.thrown_value() {
                            self.pin_value(thrown);
                        }
                        let _ = self.close_iterator_object(dom, iterator);
                        return Err(error);
                    }
                    Ok(Completion::Normal(next)) => value = next,
                    Ok(Completion::Continue(None, carried)) => take_carried(&mut value, carried),
                    Ok(abrupt) => {
                        // The pending completion must survive any user return()
                        // hook, even if that hook allocates and collects.
                        match &abrupt {
                            Completion::Return(v) | Completion::Normal(v) => self.pin_value(v),
                            Completion::Break(_, Some(v)) | Completion::Continue(_, Some(v)) => {
                                self.pin_value(v);
                            }
                            _ => {}
                        }
                        self.close_iterator_object(dom, iterator)?;
                        match abrupt {
                            Completion::Break(None, carried) => {
                                take_carried(&mut value, carried);
                                break;
                            }
                            other => return Ok(update_empty(other, &value)),
                        }
                    }
                }
                self.transient_roots.truncate(iteration_roots);
            }
            Ok(Completion::Normal(value))
        })();
        self.transient_roots.truncate(pinned);
        result
    }

    pub(super) fn evaluate_try_statement(
        &mut self,
        dom: &mut Dom,
        body: &[Statement],
        catch: Option<&CatchClause>,
        finally: Option<&[Statement]>,
    ) -> Result<Completion, JsError> {
        // A call from a return expression inside the protected try body
        // cannot discard this frame: its exception/finally handler still
        // needs to run. A nested called function has its own tail context.
        let mut result =
            self.without_tail_position(|runtime| runtime.evaluate_scoped_statements(dom, body));
        if let Err(error) = &result
            && error.kind() != JsErrorKind::ResourceLimit
            && let Some(catch) = catch
        {
            // Native engine errors materialize as standard Error instances so
            // `instanceof TypeError` and `error.stack` behave like a real
            // engine inside catch blocks.
            let value = self.error_to_thrown_value(error)?;
            let catch_environment = Rc::new(RefCell::new(EnvironmentRecord::default()));
            if let Some(parameter) = &catch.parameter {
                // The parameter's names exist, uninitialized, while a pattern's
                // defaults run, so a default that reads a later name is a
                // ReferenceError rather than a leak from an outer scope.
                let mut scope = catch_environment.borrow_mut();
                if let BindingTarget::Name(name) = parameter {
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
            self.environment.push(Rc::clone(&catch_environment));
            // CatchClauseEvaluation initializes the parameter environment
            // before evaluating the Block in its own lexical environment.
            // Closures created by parameter defaults must not see the
            // bindings subsequently declared inside the catch body.
            let caught = self
                .bind_catch_parameter(dom, catch.parameter.as_ref(), value)
                .and_then(|()| {
                    if finally.is_some() {
                        self.without_tail_position(|runtime| {
                            runtime.evaluate_scoped_statements(dom, &catch.body)
                        })
                    } else {
                        self.evaluate_scoped_statements(dom, &catch.body)
                    }
                });
            result = self.dispose_scope(dom, &catch_environment, caught);
            self.environment.pop();
        }
        if let Some(finally) = finally {
            match self.evaluate_scoped_statements(dom, finally) {
                Ok(Completion::Normal(_)) => {}
                abrupt => {
                    return abrupt.map(|completion| update_empty(completion, &JsValue::Undefined));
                }
            }
        }
        // TryStatement Evaluation applies UpdateEmpty(result, undefined)
        // even when an abrupt completion came from try, catch or finally.
        result.map(|completion| update_empty(completion, &JsValue::Undefined))
    }

    /// Initializes a `catch` clause's parameter from the thrown value. A pattern
    /// destructures it, so a `null` or `undefined` value throws, as it does for a
    /// `let` declaration.
    pub(super) fn bind_catch_parameter(
        &mut self,
        dom: &mut Dom,
        parameter: Option<&BindingTarget>,
        value: JsValue,
    ) -> Result<(), JsError> {
        match parameter {
            None => Ok(()),
            Some(BindingTarget::Name(name)) => {
                self.initialize_binding(dom, name, value, VariableKind::Let)
            }
            Some(BindingTarget::Pattern(pattern)) => {
                self.initialize_binding_pattern(dom, pattern, value, VariableKind::Let)
            }
        }
    }

    /// The JavaScript value a `catch` clause (or a rejected promise) sees for
    /// `error`: the thrown value itself, or a standard error instance.
    pub(super) fn error_to_thrown_value(&mut self, error: &JsError) -> Result<JsValue, JsError> {
        if let Some(value) = error.thrown_value().cloned() {
            return Ok(value);
        }
        if let Some(dom_kind) = error.dom_kind() {
            // A DOM failure is a `DOMException` named for its kind, not a
            // plain `Error`: `e.name` and `instanceof DOMException` are the
            // contract every Web API caller tests against.
            let name = DomExceptionName::from_dom(dom_kind);
            return self.construct_dom_exception(name, error.message());
        }
        let kind = match error.kind() {
            JsErrorKind::Syntax => ErrorKind::SyntaxError,
            JsErrorKind::Reference => ErrorKind::ReferenceError,
            JsErrorKind::Type => ErrorKind::TypeError,
            JsErrorKind::ResourceLimit => ErrorKind::RangeError,
            JsErrorKind::Dom | JsErrorKind::Throw => ErrorKind::Error,
        };
        self.construct_standard_error(kind, error.message())
    }

    /// A promise already rejected with `error`.
    pub(super) fn rejected_promise_for(&mut self, error: &JsError) -> Result<JsValue, JsError> {
        let reason = self.error_to_thrown_value(error)?;
        let (promise, result) = self.create_promise()?;
        self.reject_promise(promise, &reason);
        Ok(result)
    }

    pub(super) fn evaluate_scoped_statements(
        &mut self,
        dom: &mut Dom,
        statements: &[Statement],
    ) -> Result<Completion, JsError> {
        if !block_has_lexical_declarations(statements) {
            return self.evaluate_statements(dom, statements);
        }
        let scope = Rc::new(RefCell::new(EnvironmentRecord::default()));
        self.environment.push(Rc::clone(&scope));
        let result = self
            .instantiate_block_lexicals(statements)
            .and_then(|()| self.evaluate_statements(dom, statements));
        let result = self.dispose_scope(dom, &scope, result);
        self.environment.pop();
        result
    }

    #[allow(
        clippy::too_many_lines,
        reason = "expression dispatch mirrors the AST one-to-one"
    )]
    pub(super) fn evaluate(
        &mut self,
        dom: &mut Dom,
        expression: &Expr,
    ) -> Result<JsValue, JsError> {
        self.consume_step()?;
        let result = self.evaluate_dispatched(dom, expression);
        // Position errors at the innermost enclosing node that carries a
        // span; deeper dispatch layers attach first, so exact throw sites
        // win over enclosing wrappers.
        if let Err(error) = &result
            && error.offset().is_none()
            && let Some(offset) = expr_offset(expression)
        {
            return Err(error.clone().at_offset(offset));
        }
        result
    }

    fn evaluate_dispatched(
        &mut self,
        dom: &mut Dom,
        expression: &Expr,
    ) -> Result<JsValue, JsError> {
        match expression {
            Expr::Literal(value) => Ok(value.clone()),
            // Only an array literal or pattern reads an elision, and it handles
            // the hole itself; evaluated on its own it is `undefined`.
            Expr::Elision => Ok(JsValue::Undefined),
            Expr::RegexLiteral { pattern, flags, .. } => {
                let object = self.construct_regex(pattern, flags)?;
                Ok(JsValue::Object(object))
            }
            Expr::This => self.current_this(),
            Expr::Identifier(name) => self.lookup_binding(dom, name),
            Expr::Function {
                name,
                parameters,
                body,
                kind,
                strict,
                source,
                ..
            } => {
                let value = self.evaluate_function_expression(
                    name.as_deref(),
                    parameters,
                    body,
                    *kind,
                    *strict,
                )?;
                self.attach_function_source(&value, source);
                Ok(value)
            }
            Expr::Arrow {
                parameters,
                body,
                is_async,
                strict,
                source,
                ..
            } => {
                let value =
                    self.create_arrow_function(None, parameters, body, *is_async, *strict)?;
                self.attach_function_source(&value, source);
                Ok(value)
            }
            Expr::Class {
                name,
                super_class,
                elements,
                source,
                ..
            } => {
                let value =
                    self.evaluate_class(dom, name.as_deref(), super_class.as_deref(), elements)?;
                self.attach_function_source(&value, source);
                Ok(value)
            }
            Expr::SuperMember { property, .. } => self.read_super_property(dom, property),
            Expr::SuperComputedMember { property, .. } => {
                let (base, receiver, key) = self.super_computed_parts(dom, property)?;
                match self.property_name_of(dom, key)? {
                    PropertyName::Symbol(symbol) => {
                        self.read_super_symbol(dom, base, receiver, &symbol)
                    }
                    PropertyName::String(name) => self.read_from_base(dom, base, &name, receiver),
                }
            }
            Expr::SuperCall { arguments, .. } => {
                let class = self.class_frame().ok_or_else(|| {
                    JsError::new(JsErrorKind::Syntax, "'super' keyword unexpected here", None)
                })?;
                if !class.derived {
                    return Err(JsError::type_error(
                        "super() is only valid in derived constructors",
                    ));
                }
                let Some(super_constructor) = class
                    .constructor_object
                    .and_then(|constructor| self.realm.get_prototype(constructor))
                else {
                    return Err(JsError::type_error(
                        "super() called in a class without a parent constructor",
                    ));
                };
                let roots = self.transient_roots.len();
                self.transient_roots.push(super_constructor);
                let result = (|| {
                    let mut values = Vec::with_capacity(arguments.len());
                    for argument in arguments {
                        self.evaluate_argument(dom, argument, &mut values)?;
                    }
                    // The parent runs with the derived class's `new.target`
                    // (ECMA-262 §13.3.7.1), so a plain-function or class parent
                    // can tell which constructor the instance is for.
                    let target = self
                        .new_target_stack
                        .last()
                        .cloned()
                        .unwrap_or(JsValue::Object(super_constructor));
                    if !self.is_constructor(super_constructor) {
                        return Err(JsError::type_error("super is not a constructor"));
                    }
                    let instance =
                        self.construct_with_target(dom, super_constructor, &values, target)?;
                    let JsValue::Object(instance) = instance else {
                        return Err(JsError::type_error(
                            "super constructor returned a non-object",
                        ));
                    };
                    // [[Construct]] returns the object to bind, which can be an
                    // explicit object returned by a user or a Proxy. Never mutate
                    // its prototype; the parent constructor handles NewTarget.
                    self.bind_this(JsValue::Object(instance))?;
                    self.run_instance_fields(dom, &class, instance)?;
                    Ok(JsValue::Object(instance))
                })();
                self.transient_roots.truncate(roots);
                result
            }
            Expr::NewTarget => Ok(self
                .new_target_stack
                .last()
                .cloned()
                .unwrap_or(JsValue::Undefined)),
            Expr::PrivateMember { object, name, .. } => {
                let object = self.evaluate(dom, object)?;
                self.read_private(dom, &object, name)
            }
            Expr::PrivateIn { name, object, .. } => {
                let object = self.evaluate(dom, object)?;
                self.private_in(&object, name).map(JsValue::Boolean)
            }
            Expr::Object { properties, .. } => self.evaluate_object_literal(dom, properties),
            Expr::Array { elements, .. } => self.evaluate_array_literal(dom, elements),
            Expr::Spread(expression) => self.evaluate(dom, expression),
            // Outside a coroutine (a module's top level, which is not yet run
            // as one) suspension is unavailable, so the operand is evaluated
            // and its value stands in for the awaited or yielded result.
            Expr::Await(operand) => self.evaluate(dom, operand),
            Expr::Yield { argument, .. } => match argument {
                Some(argument) => self.evaluate(dom, argument),
                None => Ok(JsValue::Undefined),
            },
            Expr::OptionalChain(inner) => match self.evaluate(dom, inner) {
                Err(error) if error.is_optional_short_circuit() => Ok(JsValue::Undefined),
                other => other,
            },
            Expr::OptionalGuard(inner) => {
                let value = self.evaluate(dom, inner)?;
                if matches!(value, JsValue::Null | JsValue::Undefined) {
                    return Err(JsError::optional_short_circuit());
                }
                Ok(value)
            }
            Expr::Unary {
                operator: UnaryOp::Delete,
                operand,
                ..
            } => self.evaluate_delete(dom, operand),
            // `typeof identifier` never throws for undeclared bindings.
            Expr::Unary {
                operator: UnaryOp::Typeof,
                operand,
                ..
            } if matches!(operand.as_ref(), Expr::Identifier(_)) => {
                let Expr::Identifier(name) = operand.as_ref() else {
                    unreachable!("matched by the guard")
                };
                let scope = self.resolve_name(dom, name)?;
                if scope.is_none() && !self.global_name_exists(dom, name)? {
                    return Ok(JsValue::String(("undefined".to_owned()).into()));
                }
                let value = self.read_resolved_binding(dom, scope, name)?;
                self.evaluate_unary(dom, UnaryOp::Typeof, &value)
            }
            Expr::Unary {
                operator, operand, ..
            } => {
                let value = self.evaluate(dom, operand)?;
                self.evaluate_unary(dom, *operator, &value)
            }
            Expr::Binary {
                operator,
                left,
                right,
                ..
            } => self.evaluate_binary(dom, *operator, left, right),
            Expr::Conditional {
                condition,
                consequent,
                alternate,
                ..
            } => {
                if self.evaluate(dom, condition)?.is_truthy() {
                    self.evaluate(dom, consequent)
                } else {
                    self.evaluate(dom, alternate)
                }
            }
            Expr::Update {
                target,
                operator,
                prefix,
                ..
            } => {
                // `i++` is the loop-counter form; resolve the binding once and
                // avoid the owned-name clone a general assignment reference
                // would make on every iteration.
                if let Expr::Identifier(name) = target.as_ref() {
                    // One chain pass both resolves the binding and reads it;
                    // the later write uses the resolved record index.
                    let (previous, scope) = self.lookup_binding_reference(dom, name)?;
                    let numeric = self.to_numeric_value(dom, &previous)?;
                    let step = match numeric {
                        JsValue::BigInt(_) => JsValue::BigInt(JsBigInt::from_i64(1)),
                        _ => JsValue::Number(1.0),
                    };
                    let next = self.binary_operation(dom, *operator, numeric.clone(), step)?;
                    self.write_resolved_binding(dom, scope, name, next.clone())?;
                    return Ok(if *prefix { next } else { numeric });
                }
                if let Expr::Member {
                    object, property, ..
                } = target.as_ref()
                {
                    // A static member update resolves straight to the named
                    // property: no reference object, key conversion or String
                    // allocation for `obj.count++` in a loop.
                    let base = self.evaluate(dom, object)?;
                    let object = self.coerce_member_base(&base, property)?;
                    let previous = self.read_named_reference(dom, object, property, &base)?;
                    let numeric = self.to_numeric_value(dom, &previous)?;
                    let step = match numeric {
                        JsValue::BigInt(_) => JsValue::BigInt(JsBigInt::from_i64(1)),
                        _ => JsValue::Number(1.0),
                    };
                    let next = self.binary_operation(dom, *operator, numeric.clone(), step)?;
                    self.write_named_reference(dom, object, property, base, next.clone())?;
                    return Ok(if *prefix { next } else { numeric });
                }
                let reference = self.resolve_assignment_reference(dom, target)?;
                let reference = self.settle_reference(dom, reference)?;
                let previous = self.read_assignment_reference(dom, &reference)?;
                // ECMA-262 13.4.2: the operand is converted with ToNumeric, and
                // the step is 1 of that same numeric type (`1n` for a BigInt).
                // A postfix expression answers the converted old value.
                let numeric = self.to_numeric_value(dom, &previous)?;
                let step = match numeric {
                    JsValue::BigInt(_) => JsValue::BigInt(JsBigInt::from_i64(1)),
                    _ => JsValue::Number(1.0),
                };
                let next = self.binary_operation(dom, *operator, numeric.clone(), step)?;
                self.write_assignment_reference(dom, &reference, next.clone())?;
                Ok(if *prefix { next } else { numeric })
            }
            Expr::Member {
                object, property, ..
            } => {
                let evaluated = self.evaluate(dom, object)?;
                match evaluated {
                    JsValue::Object(object) => self.get_member(dom, object, property),
                    JsValue::Null | JsValue::Undefined => {
                        let object = self.coerce_member_base(&evaluated, property)?;
                        self.get_member(dom, object, property)
                    }
                    primitive => self.get_primitive_member(dom, &primitive, property),
                }
            }
            Expr::ComputedMember {
                object, property, ..
            } => {
                let evaluated = self.evaluate(dom, object)?;
                let roots = self.transient_roots.len();
                self.pin_value(&evaluated);
                let result = (|| {
                    let key_value = self.evaluate(dom, property)?;
                    self.pin_value(&key_value);
                    if matches!(evaluated, JsValue::Null | JsValue::Undefined) {
                        return Err(JsError::type_error(format!(
                            "Cannot read properties of {} (reading '{}')",
                            if matches!(evaluated, JsValue::Null) {
                                "null"
                            } else {
                                "undefined"
                            },
                            key_value.to_js_string().to_lossy()
                        )));
                    }
                    if let Some(index) = number_as_array_index(&key_value) {
                        let index = index as usize;
                        match &evaluated {
                            JsValue::Object(object) => {
                                if let Some(value) = self.realm.dense_array_data(*object, index) {
                                    return Ok(value);
                                }
                            }
                            JsValue::String(text) => {
                                if let Some(unit) = text.unit_at(index) {
                                    return Ok(JsValue::String(JsString::from_unit(unit)));
                                }
                            }
                            _ => {}
                        }
                    }
                    let key_value = self.to_property_key_value(dom, key_value)?;
                    let key = match key_value {
                        JsValue::Symbol(symbol) => {
                            let object = self.coerce_member_base(&evaluated, "[Symbol]")?;
                            return self.get_symbol_value(dom, object, &symbol);
                        }
                        JsValue::String(key) => key,
                        other => other.to_js_string(),
                    };
                    match evaluated {
                        JsValue::Object(object) => {
                            key.with_key(|key| self.get_member(dom, object, key))
                        }
                        primitive => {
                            key.with_key(|key| self.get_primitive_member(dom, &primitive, key))
                        }
                    }
                })();
                self.transient_roots.truncate(roots);
                result
            }
            Expr::New {
                constructor,
                arguments,
                offset,
            } => self.evaluate_new(dom, constructor, arguments, *offset),
            Expr::Call {
                callee,
                arguments,
                strict,
                offset,
            } => self
                .evaluate_call(dom, callee, arguments, *strict)
                .map_err(|error| self.locate_error(error, *offset, callee)),
            Expr::TaggedTemplate {
                tag,
                site,
                quasis,
                expressions,
                ..
            } => self.evaluate_tagged_template(dom, tag, site, quasis, expressions),
            Expr::Sequence(expressions) => {
                let mut value = JsValue::Undefined;
                for expression in expressions {
                    value = self.evaluate(dom, expression)?;
                }
                Ok(value)
            }
            Expr::CompoundAssignment {
                target,
                operator,
                value,
                ..
            } => {
                if let Expr::Identifier(name) = target.as_ref() {
                    let (current, scope) = self.lookup_binding_reference(dom, name)?;
                    let right = self.evaluate(dom, value)?;
                    if *operator == BinaryOp::Add
                        && matches!(current, JsValue::String(_))
                        && let Some(depth) = scope
                    {
                        match self.try_append_local_string(depth, name, current, right) {
                            Ok(result) => return Ok(result),
                            Err((current, right)) => {
                                let combined =
                                    self.binary_operation(dom, *operator, current, right)?;
                                self.write_resolved_binding(
                                    dom,
                                    Some(depth),
                                    name,
                                    combined.clone(),
                                )?;
                                return Ok(combined);
                            }
                        }
                    }
                    let combined = self.binary_operation(dom, *operator, current, right)?;
                    self.write_resolved_binding(dom, scope, name, combined.clone())?;
                    return Ok(combined);
                }
                if let Expr::Member {
                    object, property, ..
                } = target.as_ref()
                {
                    // Evaluate the base, then ToObject before reading the
                    // current value (ECMA-262 13.15.2 compound assignment).
                    let base = self.evaluate(dom, object)?;
                    let object = self.coerce_member_base(&base, property)?;
                    let current = self.read_named_reference(dom, object, property, &base)?;
                    let right = self.evaluate(dom, value)?;
                    let combined = self.binary_operation(dom, *operator, current, right)?;
                    self.write_named_reference(dom, object, property, base, combined.clone())?;
                    return Ok(combined);
                }
                let reference = self.resolve_assignment_reference(dom, target)?;
                let reference = self.settle_reference(dom, reference)?;
                let current = self.read_assignment_reference(dom, &reference)?;
                let right = self.evaluate(dom, value)?;
                // Match the plain binary path: object operands go through
                let combined = self.binary_operation(dom, *operator, current, right)?;
                self.write_assignment_reference(dom, &reference, combined.clone())?;
                Ok(combined)
            }
            Expr::Assignment {
                target,
                value,
                parenthesized_target,
                ..
            } => {
                if matches!(target.as_ref(), Expr::Array { .. } | Expr::Object { .. }) {
                    let value = self.evaluate(dom, value)?;
                    self.assign_destructuring_target(dom, target, value.clone())?;
                    return Ok(value);
                }
                if let Expr::SuperComputedMember { property, .. } = target.as_ref() {
                    // `this`, the key expression and the base run first; the value
                    // runs next, and the key converts in PutValue (ECMA-262 13.15.2).
                    let (base, receiver, key) = self.super_computed_parts(dom, property)?;
                    let roots = self.transient_roots.len();
                    if let Some(base) = base {
                        self.transient_roots.push(base);
                    }
                    self.pin_value(&receiver);
                    self.pin_value(&key);
                    let result = (|| {
                        let value = self.evaluate(dom, value)?;
                        self.pin_value(&value);
                        let key = self.property_name_of(dom, key)?;
                        self.write_super_property(dom, base, receiver, &key, value.clone())?;
                        Ok(value)
                    })();
                    self.transient_roots.truncate(roots);
                    return result;
                }
                if let Expr::Identifier(name) = target.as_ref()
                    && !parenthesized_target
                {
                    let scope = self.resolve_name(dom, name)?;
                    if let Expr::Binary {
                        operator: BinaryOp::Add,
                        left,
                        right,
                        ..
                    } = value.as_ref()
                        && let Expr::Identifier(left_name) = left.as_ref()
                        && left_name == name
                        && let Some(depth) = scope
                    {
                        let current = self.read_resolved_binding(dom, Some(depth), name)?;
                        let right_value = self.evaluate(dom, right)?;
                        match self.try_append_local_string(depth, name, current, right_value) {
                            Ok(result) => return Ok(result),
                            Err((current, right_value)) => {
                                let combined = self.binary_operation(
                                    dom,
                                    BinaryOp::Add,
                                    current,
                                    right_value,
                                )?;
                                self.write_resolved_binding(
                                    dom,
                                    Some(depth),
                                    name,
                                    combined.clone(),
                                )?;
                                return Ok(combined);
                            }
                        }
                    }
                    let value = self.evaluate_named(dom, value, name)?;
                    self.write_resolved_binding(dom, scope, name, value.clone())?;
                    return Ok(value);
                }
                if let Expr::Member {
                    object, property, ..
                } = target.as_ref()
                {
                    // `obj.prop = value` writes the named property directly:
                    // base first, then the value, then the write, matching the
                    // reference-based path without allocating a JsString key.
                    let base = self.evaluate(dom, object)?;
                    let value = self.evaluate(dom, value)?;
                    let object = self.coerce_member_base(&base, property)?;
                    self.write_named_reference(dom, object, property, base, value.clone())?;
                    return Ok(value);
                }
                if let Expr::ComputedMember {
                    object, property, ..
                } = target.as_ref()
                {
                    let base = self.evaluate(dom, object)?;
                    let key = self.evaluate(dom, property)?;
                    let value = self.evaluate(dom, value)?;
                    if let JsValue::Object(object_id) = &base
                        && let Some(index) = number_as_array_index(&key)
                        && !self.realm.numeric_prototype_risk()
                    {
                        match self
                            .realm
                            .set_dense_array_data(*object_id, index, value.clone())
                        {
                            Some(Ok(())) => return Ok(value),
                            Some(Err(())) => {
                                Self::failed_set(self.code_is_strict(), &index.to_string())?;
                                return Ok(value);
                            }
                            None => {}
                        }
                    }
                    let object = self.coerce_member_base_for_key(&base, &key)?;
                    let property = self.to_property_key_value(dom, key)?;
                    if !matches!(base, JsValue::Object(_)) {
                        let key = match property {
                            JsValue::Symbol(symbol) => PropertyName::Symbol(symbol),
                            key => PropertyName::String(key.to_js_string().to_key()),
                        };
                        self.set_primitive_property(dom, object, &key, value.clone(), base)?;
                        return Ok(value);
                    }
                    match property {
                        JsValue::Symbol(symbol) => {
                            self.set_symbol_value(dom, object, &symbol, value.clone())?;
                        }
                        property => {
                            let key = match property {
                                JsValue::String(key) => key,
                                other => other.to_js_string(),
                            };
                            key.with_key(|key| self.set_member(dom, object, key, value.clone()))?;
                        }
                    }
                    return Ok(value);
                }
                let reference = self.resolve_assignment_reference(dom, target)?;
                let value = match target.as_ref() {
                    Expr::Identifier(name) if !parenthesized_target => {
                        self.evaluate_named(dom, value, name)?
                    }
                    _ => self.evaluate(dom, value)?,
                };
                self.write_assignment_reference(dom, &reference, value.clone())?;
                Ok(value)
            }
            Expr::LogicalAssignment {
                target,
                operator,
                value,
                ..
            } => {
                if let Expr::Identifier(name) = target.as_ref() {
                    let (current, scope) = self.lookup_binding_reference(dom, name)?;
                    let short_circuits = match operator {
                        BinaryOp::LogicalAnd => !current.is_truthy(),
                        BinaryOp::LogicalOr => current.is_truthy(),
                        BinaryOp::Nullish => !matches!(current, JsValue::Null | JsValue::Undefined),
                        _ => false,
                    };
                    if short_circuits {
                        return Ok(current);
                    }
                    let value = self.evaluate_named(dom, value, name)?;
                    self.write_resolved_binding(dom, scope, name, value.clone())?;
                    return Ok(value);
                }
                if let Expr::Member {
                    object, property, ..
                } = target.as_ref()
                {
                    let base = self.evaluate(dom, object)?;
                    let object = self.coerce_member_base(&base, property)?;
                    let current = self.read_named_reference(dom, object, property, &base)?;
                    let short_circuits = match operator {
                        BinaryOp::LogicalAnd => !current.is_truthy(),
                        BinaryOp::LogicalOr => current.is_truthy(),
                        BinaryOp::Nullish => !matches!(current, JsValue::Null | JsValue::Undefined),
                        _ => false,
                    };
                    if short_circuits {
                        return Ok(current);
                    }
                    let value = self.evaluate(dom, value)?;
                    self.write_named_reference(dom, object, property, base, value.clone())?;
                    return Ok(value);
                }
                let reference = self.resolve_assignment_reference(dom, target)?;
                let reference = self.settle_reference(dom, reference)?;
                let current = self.read_assignment_reference(dom, &reference)?;
                let short_circuits = match operator {
                    BinaryOp::LogicalAnd => !current.is_truthy(),
                    BinaryOp::LogicalOr => current.is_truthy(),
                    BinaryOp::Nullish => !matches!(current, JsValue::Null | JsValue::Undefined),
                    _ => false,
                };
                if short_circuits {
                    return Ok(current);
                }
                let value = match target.as_ref() {
                    Expr::Identifier(name) => self.evaluate_named(dom, value, name)?,
                    _ => self.evaluate(dom, value)?,
                };
                self.write_assignment_reference(dom, &reference, value.clone())?;
                Ok(value)
            }
        }
    }

    /// The base object and the unconverted key of `object[property]`. The base
    /// is checked for `null` and `undefined` here, before any key conversion
    /// (ECMA-262 `GetValue` and `PutValue` both coerce the base first), so the
    /// key stays a value and the caller decides when `ToPropertyKey` runs.
    /// Converts a [`AssignmentReference::Pending`] reference: `ToObject` on its
    /// base, then `ToPropertyKey` on its key, each once (ECMA-262 6.2.5.5). Any
    /// other reference is already settled.
    pub(super) fn settle_reference(
        &mut self,
        dom: &mut Dom,
        reference: AssignmentReference,
    ) -> Result<AssignmentReference, JsError> {
        let AssignmentReference::Pending { base, key } = reference else {
            return Ok(reference);
        };
        let object = self.coerce_member_base_for_key(&base, &key)?;
        let key = self.property_name_of(dom, key)?;
        if !matches!(base, JsValue::Object(_)) {
            return Ok(AssignmentReference::PrimitiveProperty {
                object,
                receiver: base,
                key,
            });
        }
        Ok(match key {
            PropertyName::Symbol(symbol) => AssignmentReference::SymbolProperty { object, symbol },
            PropertyName::String(property) => AssignmentReference::Property { object, property },
        })
    }

    /// `ToPropertyKey` of a computed key, as the [`PropertyName`] it addresses: a
    /// symbol keeps its identity, and anything else becomes its string.
    pub(super) fn property_name_of(
        &mut self,
        dom: &mut Dom,
        key: JsValue,
    ) -> Result<PropertyName, JsError> {
        Ok(match self.to_property_key_value(dom, key)? {
            JsValue::Symbol(symbol) => PropertyName::Symbol(symbol),
            key => PropertyName::String(key.to_js_string().to_key()),
        })
    }

    pub(super) fn resolve_assignment_reference(
        &mut self,
        dom: &mut Dom,
        target: &Expr,
    ) -> Result<AssignmentReference, JsError> {
        match target {
            Expr::Call { .. } if !self.code_is_strict() => {
                // Annex B runtime errors for function-call assignment targets:
                // evaluate the call itself, but there is no reference to read
                // or write, so neither value coercion nor the RHS executes.
                self.evaluate(dom, target)?;
                Err(JsError::reference("invalid assignment target: call result"))
            }
            Expr::Identifier(name) => Ok(AssignmentReference::Binding {
                name: name.clone(),
                scope: self.resolve_name(dom, name)?,
            }),
            Expr::Member {
                object, property, ..
            } => {
                let base = self.evaluate(dom, object)?;
                Ok(AssignmentReference::Pending {
                    base,
                    key: JsValue::String(property.clone().into()),
                })
            }
            Expr::ComputedMember {
                object, property, ..
            } => {
                let base = self.evaluate(dom, object)?;
                let rooted = self.transient_roots.len();
                self.pin_value(&base);
                let key = self.evaluate(dom, property);
                self.transient_roots.truncate(rooted);
                Ok(AssignmentReference::Pending { base, key: key? })
            }
            Expr::PrivateMember { object, name, .. } => {
                let evaluated = self.evaluate(dom, object)?;
                let object = self.coerce_member_base(&evaluated, name)?;
                Ok(AssignmentReference::Private {
                    object,
                    name: name.clone(),
                })
            }
            Expr::SuperMember { property, .. } => {
                let receiver = self.current_this()?;
                let base = self.super_prototype()?;
                Ok(AssignmentReference::SuperProperty {
                    base,
                    receiver,
                    property: PropertyName::String(property.clone()),
                })
            }
            Expr::SuperComputedMember { property, .. } => {
                let (base, receiver, key) = self.super_computed_parts(dom, property)?;
                let key = self.property_name_of(dom, key)?;
                Ok(AssignmentReference::SuperProperty {
                    base,
                    receiver,
                    property: key,
                })
            }
            _ => Err(JsError::new(
                JsErrorKind::Syntax,
                "invalid assignment target",
                None,
            )),
        }
    }

    /// `BindingInitialization` (ECMA-262 8.5.3): walk a declaration pattern
    /// and initialize each leaf binding.
    ///
    /// This is deliberately *not* an `assign_destructuring_target` call on a
    /// synthesized target. The array form draws its values from the iterator
    /// protocol: `var [a] = map` binds the map's first entry, `var [a] = new
    /// Uint8Array(..)` goes through `@@iterator`, and a source with no
    /// `@@iterator` throws a `TypeError` instead of quietly reading indexed
    /// properties off an object that happens to have them.
    pub(super) fn initialize_binding_pattern(
        &mut self,
        dom: &mut Dom,
        pattern: &BindingPattern,
        value: JsValue,
        kind: VariableKind,
    ) -> Result<(), JsError> {
        let roots = self.transient_roots.len();
        self.pin_value(&value);
        let outcome = self.initialize_binding_pattern_inner(dom, pattern, value, kind);
        self.transient_roots.truncate(roots);
        outcome
    }

    fn initialize_binding_pattern_inner(
        &mut self,
        dom: &mut Dom,
        pattern: &BindingPattern,
        value: JsValue,
        kind: VariableKind,
    ) -> Result<(), JsError> {
        match pattern {
            BindingPattern::Identifier(name) => self.initialize_binding(dom, name, value, kind),
            BindingPattern::Default {
                pattern,
                value: fallback,
            } => {
                let value = if matches!(value, JsValue::Undefined) {
                    match pattern.as_ref() {
                        BindingPattern::Identifier(name) => {
                            self.evaluate_named(dom, fallback, name)?
                        }
                        _ => self.evaluate(dom, fallback)?,
                    }
                } else {
                    value
                };
                self.initialize_binding_pattern(dom, pattern, value, kind)
            }
            BindingPattern::Object { properties, rest } => {
                // `BindingInitialization` for an object pattern starts from
                // `RequireObjectCoercible`: `null` and `undefined` throw,
                // while a primitive boxes so `var {length} = 'abc'` works.
                if matches!(value, JsValue::Null | JsValue::Undefined) {
                    return Err(JsError::type_error(format!(
                        "Cannot destructure '{}' as it is {}",
                        value.to_js_string(),
                        value.to_js_string()
                    )));
                }
                let object = self.to_object(&value)?;
                let mut excluded: Vec<PropertyName> = Vec::new();
                for (key, pattern) in properties {
                    let name = match key {
                        PropertyKey::Static(name) => PropertyName::String(name.as_str().to_owned()),
                        PropertyKey::Computed(expression) => {
                            let computed = self.evaluate(dom, expression)?;
                            self.property_name_of(dom, computed)?
                        }
                        PropertyKey::Spread => {
                            unreachable!("the rest element is parsed separately")
                        }
                        PropertyKey::Private(_) => {
                            unreachable!("a binding pattern cannot carry a private name")
                        }
                    };
                    // Read before pushing the exclusion so the getter runs even
                    // when a later property repeats the key.
                    let property_value =
                        self.get_property_from(dom, object, &name, value.clone())?;
                    excluded.push(name);
                    self.initialize_binding_pattern(dom, pattern, property_value, kind)?;
                }
                if let Some(rest) = rest {
                    let object = self.create_object_rest(dom, &value, &excluded)?;
                    self.initialize_binding_pattern(dom, rest, JsValue::Object(object), kind)?;
                }
                Ok(())
            }
            BindingPattern::Array { elements, rest } => {
                let mut iterator = ArrayDestructuring::open(self, dom, &value)?;
                let pinned = self.transient_roots.len();
                self.transient_roots.push(iterator.iterator);
                self.pin_value(&iterator.next);
                // An abrupt completion part-way through the pattern still has
                // to close the iterator, or a source holding a resource leaks
                // it. The original error wins; `close` never masks it.
                let outcome = (|| -> Result<(), JsError> {
                    for element in elements {
                        match element {
                            Some(pattern) => {
                                let element = iterator.next(self, dom)?;
                                self.initialize_binding_pattern(dom, pattern, element, kind)?;
                            }
                            // An elision still advances the iterator, but
                            // never reads the discarded value accessor.
                            None => iterator.elide(self, dom)?,
                        }
                    }
                    match rest {
                        Some(rest) => {
                            let remaining = iterator.rest(self, dom)?;
                            self.initialize_binding_pattern(
                                dom,
                                rest,
                                JsValue::Object(remaining),
                                kind,
                            )?;
                        }
                        // A pattern that consumed fewer values than the source
                        // offers must close the iterator rather than drain it,
                        // or an endless generator would never terminate.
                        None => iterator.close_normal(self, dom)?,
                    }
                    Ok(())
                })();
                if let Err(error) = &outcome {
                    if let Some(value) = error.thrown_value() {
                        self.pin_value(value);
                    }
                    iterator.close(self, dom);
                }
                self.transient_roots.truncate(pinned);
                outcome
            }
        }
    }

    /// The reference of a simple `DestructuringAssignmentTarget`, evaluated before
    /// the iterator steps for its element (ECMA-262 13.15.5.5 `AssignmentElement` step
    /// 1 and `AssignmentRestElement` step 1). A target under a default counts by its
    /// own target. A pattern has no reference, so `None`.
    fn pre_resolve_target(
        &mut self,
        dom: &mut Dom,
        target: &Expr,
    ) -> Result<Option<AssignmentReference>, JsError> {
        let simple = match target {
            Expr::Assignment { target, .. } => target.as_ref(),
            other => other,
        };
        match simple {
            Expr::Identifier(_)
            | Expr::Member { .. }
            | Expr::ComputedMember { .. }
            | Expr::PrivateMember { .. }
            | Expr::SuperMember { .. }
            | Expr::SuperComputedMember { .. } => {
                self.resolve_assignment_reference(dom, simple).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Writes `value` to an element target. A reference resolved beforehand is
    /// written after the target's default applies; without one the target is a
    /// pattern, which assigns itself (13.15.5.5 `AssignmentElement` steps 3 and 4).
    fn assign_element(
        &mut self,
        dom: &mut Dom,
        target: &Expr,
        reference: Option<AssignmentReference>,
        value: JsValue,
    ) -> Result<(), JsError> {
        let Some(reference) = reference else {
            return self.assign_destructuring_target(dom, target, value);
        };
        let value = match target {
            Expr::Assignment {
                target: inner,
                value: default,
                ..
            } if matches!(value, JsValue::Undefined) => match inner.as_ref() {
                Expr::Identifier(name) => self.evaluate_named(dom, default, name)?,
                _ => self.evaluate(dom, default)?,
            },
            _ => value,
        };
        self.pin_value(&value);
        self.write_assignment_reference(dom, &reference, value)
    }

    /// Evaluate a simple target reference before obtaining the element, then
    /// keep it and the obtained value alive through default evaluation and
    /// `PutValue`. Nested literal patterns begin only after the element is read.
    fn assign_pattern_element_from(
        &mut self,
        dom: &mut Dom,
        target: &Expr,
        obtain: impl FnOnce(&mut Self, &mut Dom) -> Result<JsValue, JsError>,
    ) -> Result<(), JsError> {
        let roots = self.transient_roots.len();
        let outcome = (|| {
            let reference = self.pre_resolve_target(dom, target)?;
            if let Some(reference) = &reference {
                self.transient_roots
                    .extend(reference.object_roots().into_iter().flatten());
            }
            let value = obtain(self, dom)?;
            self.pin_value(&value);
            self.assign_element(dom, target, reference, value)
        })();
        self.transient_roots.truncate(roots);
        outcome
    }

    pub(super) fn assign_destructuring_target(
        &mut self,
        dom: &mut Dom,
        target: &Expr,
        value: JsValue,
    ) -> Result<(), JsError> {
        let roots = self.transient_roots.len();
        self.pin_value(&value);
        let outcome = self.assign_destructuring_target_inner(dom, target, value);
        self.transient_roots.truncate(roots);
        outcome
    }

    fn assign_destructuring_target_inner(
        &mut self,
        dom: &mut Dom,
        target: &Expr,
        value: JsValue,
    ) -> Result<(), JsError> {
        match target {
            Expr::Identifier(_)
            | Expr::Member { .. }
            | Expr::ComputedMember { .. }
            | Expr::PrivateMember { .. }
            | Expr::SuperMember { .. }
            | Expr::SuperComputedMember { .. } => {
                let reference = self.resolve_assignment_reference(dom, target)?;
                self.transient_roots
                    .extend(reference.object_roots().into_iter().flatten());
                self.write_assignment_reference(dom, &reference, value)
            }
            Expr::Assignment {
                target,
                value: default,
                ..
            } => {
                let value = if matches!(value, JsValue::Undefined) {
                    match target.as_ref() {
                        Expr::Identifier(name) => self.evaluate_named(dom, default, name)?,
                        _ => self.evaluate(dom, default)?,
                    }
                } else {
                    value
                };
                self.assign_destructuring_target(dom, target, value)
            }
            Expr::Array {
                elements: targets, ..
            } => {
                // Like a binding pattern, an assignment pattern takes only the
                // values its elements need, and closes the iterator if it stops
                // before the source is done (ECMA-262 13.15.5.5).
                let mut iterator = ArrayDestructuring::open(self, dom, &value)?;
                let pinned = self.transient_roots.len();
                self.transient_roots.push(iterator.iterator);
                self.pin_value(&iterator.next);
                let outcome = (|| -> Result<(), JsError> {
                    for target in targets {
                        match target {
                            Expr::Elision => iterator.elide(self, dom)?,
                            // A rest target is the last element and takes what is left.
                            Expr::Spread(target) => {
                                return self.assign_pattern_element_from(
                                    dom,
                                    target,
                                    |runtime, dom| iterator.rest(runtime, dom).map(JsValue::Object),
                                );
                            }
                            target => {
                                self.assign_pattern_element_from(dom, target, |runtime, dom| {
                                    iterator.next(runtime, dom)
                                })?;
                            }
                        }
                    }
                    iterator.close_normal(self, dom)
                })();
                if let Err(error) = &outcome {
                    if let Some(value) = error.thrown_value() {
                        self.pin_value(value);
                    }
                    iterator.close(self, dom);
                }
                self.transient_roots.truncate(pinned);
                outcome
            }
            Expr::Object { properties, .. } => {
                // `DestructuringAssignmentEvaluation` for an object pattern
                // starts with `RequireObjectCoercible`, which throws for
                // `null` and `undefined` while a primitive boxes into its
                // wrapper. The earlier version of this comment claimed
                // `ToObject` and invented a fresh object for the nullish
                // case; that is not what the specification says, and it left
                // `({a} = undefined)` silently assigning `undefined` where
                // every real engine throws.
                if matches!(value, JsValue::Null | JsValue::Undefined) {
                    return Err(JsError::type_error(format!(
                        "Cannot destructure '{}' as it is {}",
                        value.to_js_string(),
                        value.to_js_string()
                    )));
                }
                let object = self.to_object(&value)?;
                let mut excluded: Vec<PropertyName> = Vec::new();
                for property in properties {
                    if matches!(&property.key, PropertyKey::Spread) {
                        self.assign_pattern_element_from(dom, &property.value, |runtime, dom| {
                            runtime
                                .create_object_rest(dom, &value, &excluded)
                                .map(JsValue::Object)
                        })?;
                        continue;
                    }
                    let key = match &property.key {
                        PropertyKey::Static(key) => PropertyName::String(key.as_str().to_owned()),
                        PropertyKey::Computed(expression) => {
                            let computed = self.evaluate(dom, expression)?;
                            self.property_name_of(dom, computed)?
                        }
                        PropertyKey::Spread => unreachable!("spread handled above"),
                        PropertyKey::Private(_) => {
                            unreachable!("object literals cannot carry private names")
                        }
                    };
                    // The property name converts first, then a simple
                    // assignment target reference (including a defaulted
                    // target) is evaluated before GetV. Preserve the original
                    // receiver for inherited getters on primitive RHS values.
                    self.assign_pattern_element_from(dom, &property.value, |runtime, dom| {
                        runtime.get_property_from(dom, object, &key, value.clone())
                    })?;
                    excluded.push(key);
                }
                Ok(())
            }
            _ => Err(JsError::syntax(
                "invalid destructuring assignment target",
                0,
            )),
        }
    }

    // PutValue uses ToObject(base) as target, but retains the original
    // primitive as receiver; an inherited setter can still accept it.
    fn set_primitive_property(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        key: &PropertyName,
        value: JsValue,
        receiver: JsValue,
    ) -> Result<(), JsError> {
        if !self.set_value_with_receiver(dom, object, key, value, receiver)?
            && self.code_is_strict()
        {
            return Err(JsError::type_error("cannot assign a primitive property"));
        }
        Ok(())
    }

    fn read_named_reference(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        property: &str,
        base: &JsValue,
    ) -> Result<JsValue, JsError> {
        if matches!(base, JsValue::Object(_)) {
            self.get_member(dom, object, property)
        } else {
            self.get_property_from(
                dom,
                object,
                &PropertyName::String(property.to_owned()),
                base.clone(),
            )
        }
    }

    fn write_named_reference(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        property: &str,
        base: JsValue,
        value: JsValue,
    ) -> Result<(), JsError> {
        if matches!(base, JsValue::Object(_)) {
            self.set_member(dom, object, property, value)
        } else {
            self.set_primitive_property(
                dom,
                object,
                &PropertyName::String(property.to_owned()),
                value,
                base,
            )
        }
    }

    pub(super) fn read_assignment_reference(
        &mut self,
        dom: &mut Dom,
        reference: &AssignmentReference,
    ) -> Result<JsValue, JsError> {
        match reference {
            AssignmentReference::Binding { name, scope } => {
                self.read_resolved_binding(dom, *scope, name)
            }
            AssignmentReference::Pending { .. } => {
                let settled = self.settle_reference(dom, reference.clone())?;
                self.read_assignment_reference(dom, &settled)
            }
            AssignmentReference::Property { object, property } => {
                self.get_member(dom, *object, property)
            }
            AssignmentReference::SymbolProperty { object, symbol } => {
                self.get_symbol_value(dom, *object, symbol)
            }
            AssignmentReference::PrimitiveProperty {
                object,
                receiver,
                key,
            } => self.get_property_from(dom, *object, key, receiver.clone()),
            AssignmentReference::Private { object, name } => {
                self.read_private(dom, &JsValue::Object(*object), name)
            }
            AssignmentReference::SuperProperty {
                base,
                receiver,
                property,
            } => match property {
                PropertyName::String(name) => {
                    self.read_from_base(dom, *base, name, receiver.clone())
                }
                PropertyName::Symbol(symbol) => {
                    self.read_super_symbol(dom, *base, receiver.clone(), symbol)
                }
            },
        }
    }

    pub(super) fn write_assignment_reference(
        &mut self,
        dom: &mut Dom,
        reference: &AssignmentReference,
        value: JsValue,
    ) -> Result<(), JsError> {
        match reference {
            AssignmentReference::Binding { name, scope } => {
                self.write_resolved_binding(dom, *scope, name, value)
            }
            AssignmentReference::Pending { base, key } => {
                if let (JsValue::Object(object), Some(index)) = (base, number_as_array_index(key))
                    && !self.realm.numeric_prototype_risk()
                {
                    match self
                        .realm
                        .set_dense_array_data(*object, index, value.clone())
                    {
                        Some(Ok(())) => return Ok(()),
                        Some(Err(())) => {
                            return Self::failed_set(self.code_is_strict(), &index.to_string());
                        }
                        None => {}
                    }
                }
                let settled = self.settle_reference(dom, reference.clone())?;
                self.write_assignment_reference(dom, &settled, value)
            }
            AssignmentReference::Property { object, property } => {
                self.set_member(dom, *object, property, value)
            }
            AssignmentReference::SymbolProperty { object, symbol } => {
                self.set_symbol_value(dom, *object, symbol, value)
            }
            AssignmentReference::PrimitiveProperty {
                object,
                receiver,
                key,
            } => self.set_primitive_property(dom, *object, key, value, receiver.clone()),
            AssignmentReference::Private { object, name } => {
                self.write_private(dom, &JsValue::Object(*object), name, value)
            }
            AssignmentReference::SuperProperty {
                base,
                receiver,
                property,
            } => self.write_super_property(dom, *base, receiver.clone(), property, value),
        }
    }

    /// The result of `delete` on a property reference: a failed delete in strict
    /// mode code is a `TypeError` (ECMA-262 13.5.1.2 step 5.c).
    fn refuse_failed_delete(&self, deleted: bool) -> Result<JsValue, JsError> {
        if !deleted && self.code_is_strict() {
            return Err(JsError::type_error(
                "cannot delete a non-configurable property in strict code",
            ));
        }
        Ok(JsValue::Boolean(deleted))
    }

    pub(super) fn evaluate_delete(
        &mut self,
        dom: &mut Dom,
        operand: &Expr,
    ) -> Result<JsValue, JsError> {
        match operand {
            Expr::Member { .. }
            | Expr::ComputedMember { .. }
            | Expr::SuperMember { .. }
            | Expr::SuperComputedMember { .. } => {
                // 13.3.7.1 step 2: a super reference reads `this` before the
                // property expression runs, so an uninitialized `this` throws first.
                if matches!(
                    operand,
                    Expr::SuperMember { .. } | Expr::SuperComputedMember { .. }
                ) {
                    self.current_this()?;
                }
                let reference = self.resolve_assignment_reference(dom, operand)?;
                let reference = self.settle_reference(dom, reference)?;
                match reference {
                    AssignmentReference::Pending { .. } => {
                        unreachable!("a reference is settled before it is deleted");
                    }
                    AssignmentReference::Property { object, property } => {
                        if let Some(ObjectHost::DataSet(node)) = self.realm.host(object) {
                            return Ok(JsValue::Boolean(JsRuntime::delete_dataset_member(
                                dom, node, &property,
                            )?));
                        }
                        self.ensure_deferred_namespace(dom, object, Some(&property))?;
                        let deleted = self.delete_property_value(dom, object, &property)?;
                        self.refuse_failed_delete(deleted)
                    }
                    AssignmentReference::SymbolProperty { object, symbol } => {
                        let key = PropertyName::Symbol(symbol);
                        let deleted = self.delete_property_on(dom, object, &key)?;
                        self.refuse_failed_delete(deleted)
                    }
                    AssignmentReference::PrimitiveProperty { object, key, .. } => {
                        let deleted = self.delete_property_on(dom, object, &key)?;
                        self.refuse_failed_delete(deleted)
                    }
                    // ECMA-262 13.5.1.2: deleting a super reference throws a
                    // ReferenceError once the reference is evaluated.
                    AssignmentReference::SuperProperty { .. } => {
                        Err(JsError::reference("super properties cannot be deleted"))
                    }
                    AssignmentReference::Private { .. } => Err(JsError::new(
                        JsErrorKind::Syntax,
                        "private members cannot be deleted",
                        None,
                    )),
                    AssignmentReference::Binding { .. } => {
                        unreachable!("member expressions resolve to property references");
                    }
                }
            }
            Expr::Identifier(name) => match self.resolve_name(dom, name)? {
                // A binding in a `with` object environment is deleted from that
                // object (ECMA-262 9.1.1.2.7). A declarative binding goes only when
                // eval code created it deletable.
                Some(depth) => match self.with_object_at(depth) {
                    Some(object) => Ok(JsValue::Boolean(
                        self.delete_property_value(dom, object, name)?,
                    )),
                    None => Ok(JsValue::Boolean(self.delete_scope_binding(depth, name))),
                },
                None => self.delete_global_name(dom, name),
            },
            _ => {
                self.evaluate(dom, operand)?;
                Ok(JsValue::Boolean(true))
            }
        }
    }

    /// `delete name` where no local or `with` binding holds the name: the global
    /// declarative record, the global object, or an unresolvable reference.
    fn delete_global_name(&mut self, dom: &mut Dom, name: &str) -> Result<JsValue, JsError> {
        // A name in the global declarative record is not deletable (ECMA-262
        // 9.1.1.4.7).
        if self.global_bindings().contains_key(name) {
            return Ok(JsValue::Boolean(false));
        }
        // An unresolvable reference deletes to true (ECMA-262 13.5.1.2 step 3); a
        // global-object property goes if it is configurable.
        if self.realm.global(name).is_none() {
            return Ok(JsValue::Boolean(true));
        }
        let global = self.realm.global_object();
        Ok(JsValue::Boolean(
            self.delete_property_value(dom, global, name)?,
        ))
    }

    /// ECMA-262 [[Get]]: read a property through the prototype chain,
    /// invoking accessor getters with `this` bound to the original receiver.
    /// Ordinary property reads keep using `Realm::get_property` fast paths;
    /// this entry point is required wherever accessors may exist.
    /// The active `this` binding, walking the environment chain past block
    /// and arrow scopes. Top-level code has no binding and sees the global
    /// object; a derived constructor's binding is uninitialized until
    /// `super()` runs.
    pub(super) fn current_this(&self) -> Result<JsValue, JsError> {
        for environment in self.environment.iter().rev() {
            let environment = environment.borrow();
            if let Some(binding) = environment.bindings.get("this") {
                if !binding.initialized {
                    return Err(JsError::reference(
                        "must call super constructor before accessing 'this'",
                    ));
                }
                return Ok(binding.value.clone());
            }
        }
        Ok(JsValue::Object(self.realm.global_object()))
    }

    /// `BindThisValue` (ECMA-262 9.1.1.3.1): bind `this` in the nearest
    /// environment that declares it (the active derived constructor's call
    /// environment). A second `super()` finds the binding already initialized.
    pub(super) fn bind_this(&mut self, value: JsValue) -> Result<(), JsError> {
        for environment in self.environment.iter().rev() {
            let mut environment = environment.borrow_mut();
            if let Some(binding) = environment.bindings.get_mut("this") {
                if binding.initialized {
                    return Err(JsError::reference(
                        "super() may only be called once in a derived constructor",
                    ));
                }
                binding.value = value;
                binding.initialized = true;
                return Ok(());
            }
        }
        Ok(())
    }

    /// A lazy prototype is an ordinary data property. Materialize its actual
    /// value before exposing it through a read or a descriptor.
    pub(super) fn ensure_function_prototype(&mut self, owner: ObjectId) -> Result<(), JsError> {
        if self.realm.has_deferred_function_prototype(owner) {
            self.with_transient_roots(&[owner], |runtime| runtime.ensure_heap_capacity(1))?;
            self.realm.materialize_function_prototype(owner);
        }
        Ok(())
    }

    pub(super) fn ensure_inherited_function_prototype(
        &mut self,
        object: ObjectId,
    ) -> Result<(), JsError> {
        if let Some((_, owner)) = self
            .realm
            .get_property_descriptor_with_origin(object, "prototype")
            && self.realm.has_deferred_function_prototype(owner)
        {
            self.with_transient_roots(&[object], |runtime| {
                runtime.ensure_function_prototype(owner)
            })?;
        }
        Ok(())
    }

    pub(super) fn get_value(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        key: &str,
    ) -> Result<JsValue, JsError> {
        if key == "prototype" {
            self.ensure_inherited_function_prototype(object)?;
        }
        match self.realm.get_descriptor(object, key) {
            Some(descriptor) if descriptor.is_accessor() => {
                // OrdinaryGet found this descriptor; no getter means undefined,
                // even if an ancestor has another accessor for the same key.
                match descriptor.getter {
                    Some(getter) => self.call_with_this(dom, getter, &[], JsValue::Object(object)),
                    None => Ok(JsValue::Undefined),
                }
            }
            Some(descriptor) => Ok(descriptor.value),
            None => Ok(JsValue::Undefined),
        }
    }

    /// Iterator consumers that immediately step may check the captured next
    /// method here. Destructuring must retain the unchecked record instead.
    pub(super) fn get_iterator(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<Option<(ObjectId, ObjectId)>, JsError> {
        let Some((iterator, next)) = self.get_iterator_record(dom, value)? else {
            return Ok(None);
        };
        let next = self.iterator_next_method(&next)?;
        Ok(Some((iterator, next)))
    }

    /// `GetIteratorFromMethod` (ECMA-262 7.4.1): retrieve next once as a value.
    /// Callability is tested by `IteratorNext`, not when forming the record.
    pub(super) fn get_iterator_record(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<Option<(ObjectId, JsValue)>, JsError> {
        let pinned = self.transient_roots.len();
        let result = (|| {
            // Primitive wrappers have no own symbol properties. Start from
            // their realm intrinsic prototype and retain the actual primitive
            // as [[Get]]/Call receiver, avoiding a temporary String wrapper.
            let target = match value {
                JsValue::Object(object) => *object,
                JsValue::String(_) => self.realm.string_prototype(),
                JsValue::Number(_) => self.realm.number_primitive_prototype(),
                JsValue::Boolean(_) => self.realm.boolean_primitive_prototype(),
                JsValue::BigInt(_) => self.realm.bigint_prototype(),
                JsValue::Symbol(_) => self.to_object(value)?,
                JsValue::Null | JsValue::Undefined => return Ok(None),
            };
            self.with_transient_roots(&[target], |runtime| {
                let key = PropertyName::Symbol(JsSymbol::well_known("@@iterator"));
                let method = runtime.get_property_from(dom, target, &key, value.clone())?;
                let method = match method {
                    JsValue::Undefined | JsValue::Null => return Ok(None),
                    JsValue::Object(method) if Self::is_callable_object(method, &runtime.realm) => {
                        method
                    }
                    _ => return Err(JsError::type_error("@@iterator is not callable")),
                };
                let result = runtime.call_with_this(dom, method, &[], value.clone())?;
                let JsValue::Object(iterator) = result else {
                    return Err(JsError::type_error("iterator result is not an object"));
                };
                let next = runtime.with_transient_roots(&[iterator], |runtime| {
                    runtime.get_member(dom, iterator, "next")
                })?;
                Ok(Some((iterator, next)))
            })
        })();
        self.transient_roots.truncate(pinned);
        result
    }

    fn iterator_next_method(&self, next: &JsValue) -> Result<ObjectId, JsError> {
        match next {
            JsValue::Object(next) if Self::is_callable_object(*next, &self.realm) => Ok(*next),
            _ => Err(JsError::type_error("iterator has no callable 'next'")),
        }
    }

    /// Shared IteratorStep/IteratorStepValue used by both ordinary and
    /// resumable array destructuring. Only an actual step calls next.
    pub(super) fn destructuring_iterator_step(
        &mut self,
        dom: &mut Dom,
        iterator: ObjectId,
        next: &JsValue,
        want_value: bool,
    ) -> Result<Option<JsValue>, JsError> {
        let next = self.iterator_next_method(next)?;
        if want_value {
            return self.iterator_next(dom, iterator, next);
        }
        let result = self.call_with_this(dom, next, &[], JsValue::Object(iterator))?;
        let JsValue::Object(result) = result else {
            return Err(JsError::type_error("iterator result is not an object"));
        };
        self.with_transient_roots(&[result], |runtime| {
            Ok((!runtime.get_member(dom, result, "done")?.is_truthy())
                .then_some(JsValue::Undefined))
        })
    }

    /// Step an iterator; `Ok(None)` marks exhaustion (`done`).
    pub(super) fn iterator_next(
        &mut self,
        dom: &mut Dom,
        iterator: ObjectId,
        next: ObjectId,
    ) -> Result<Option<JsValue>, JsError> {
        // The intrinsic creates a fresh ordinary result with own data properties.
        // No script can observe this intermediate object. Preserve the charges
        // for the call and the done/value reads, and keep custom next observable.
        if matches!(
            (self.realm.host_ref(next), self.realm.host_ref(iterator)),
            (Some(ObjectHost::NativeFunction(NativeFunction::IteratorHostNext(expected))),
             Some(ObjectHost::CollectionIterator {kind, ..})) if expected == kind
        ) && self.realm.object_realm(next) == self.realm.current_realm()
        {
            self.consume_step()?;
            self.check_call_depth()?;
            let value = self.advance_collection_iterator(iterator)?;
            self.consume_step()?;
            if value.is_some() {
                self.consume_step()?;
            }
            return Ok(value);
        }
        if matches!(
            (self.realm.host_ref(next), self.realm.host_ref(iterator)),
            (
                Some(ObjectHost::NativeFunction(
                    NativeFunction::ArrayIteratorNext
                )),
                Some(ObjectHost::ArrayIterator { .. })
            )
        ) && self.realm.object_realm(next) == self.realm.current_realm()
        {
            self.consume_step()?;
            self.check_call_depth()?;
            let value = self.advance_array_iterator(dom, iterator)?;
            self.consume_step()?;
            if value.is_some() {
                self.consume_step()?;
            }
            return Ok(value);
        }
        let result = self.call_with_this(dom, next, &[], JsValue::Object(iterator))?;
        let JsValue::Object(result) = result else {
            return Err(JsError::type_error("iterator result is not an object"));
        };
        // IteratorStep reads `done` and `value` with [[Get]], so getters run
        // and their errors propagate (ECMA-262 7.4.5-7.4.6).
        self.with_transient_roots(&[result], |runtime| {
            if runtime.get_member(dom, result, "done")?.is_truthy() {
                return Ok(None);
            }
            Ok(Some(runtime.get_member(dom, result, "value")?))
        })
    }

    /// Drain through the actual iterator protocol where a materialized list
    /// is required (spread arguments and `WebIDL` sequences). Unlike for-of,
    /// these consumers really need a list; a non-iterable is a `TypeError`.
    pub(super) fn iterate_values(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<Vec<JsValue>, JsError> {
        let Some((iterator, next)) = self.get_iterator(dom, value)? else {
            return Err(JsError::type_error(format!(
                "{} is not iterable",
                describe_source(value)
            )));
        };
        let pinned = self.transient_roots.len();
        self.transient_roots.extend([iterator, next]);
        let result = (|| {
            let mut values = Vec::new();
            while let Some(step) = self.iterator_next(dom, iterator, next)? {
                self.pin_value(&step);
                values.push(step);
            }
            Ok(values)
        })();
        self.transient_roots.truncate(pinned);
        result
    }

    /// [[Get]] for a symbol-keyed property.
    pub(super) fn get_symbol_value(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        symbol: &JsSymbol,
    ) -> Result<JsValue, JsError> {
        if matches!(self.realm.host_ref(object), Some(ObjectHost::Proxy { .. })) {
            let key = PropertyName::Symbol(symbol.clone());
            return self.proxy_get_property(dom, object, &key, JsValue::Object(object));
        }
        match self.realm.get_symbol_descriptor(object, symbol) {
            Some(descriptor) if descriptor.is_accessor() => {
                let Some(getter) = descriptor.getter else {
                    return Ok(JsValue::Undefined);
                };
                self.call_with_this(dom, getter, &[], JsValue::Object(object))
            }
            Some(descriptor) => Ok(descriptor.value),
            None => Ok(JsValue::Undefined),
        }
    }

    /// [[Set]] for a symbol-keyed property.
    pub(super) fn set_symbol_value(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        symbol: &JsSymbol,
        value: JsValue,
    ) -> Result<(), JsError> {
        // PutValue propagates a refusal only in strict code.
        let strict = self.code_is_strict();
        if matches!(self.realm.host_ref(object), Some(ObjectHost::Proxy { .. })) {
            let key = PropertyName::Symbol(symbol.clone());
            return if self.proxy_set_property(dom, object, &key, value, JsValue::Object(object))? {
                Ok(())
            } else {
                Self::failed_set(strict, "symbol property")
            };
        }
        if let Some(own) = self.realm.own_symbol_property(object, symbol) {
            if own.is_accessor() {
                return match own.setter {
                    Some(setter) => {
                        self.call_with_this(dom, setter, &[value], JsValue::Object(object))?;
                        Ok(())
                    }
                    None => Self::failed_set(strict, "symbol property"),
                };
            }
            if !own.writable {
                return Self::failed_set(strict, "symbol property");
            }
            self.realm
                .define_symbol_property(object, symbol, PropertyDescriptor { value, ..own });
            return Ok(());
        }
        if self.realm.has_proxy_objects()
            && let Some(proxy) = self.inherited_symbol_set_proxy(object, symbol)
        {
            let key = PropertyName::Symbol(symbol.clone());
            return if self.proxy_set_property(dom, proxy, &key, value, JsValue::Object(object))? {
                Ok(())
            } else {
                Self::failed_set(strict, "symbol property")
            };
        }
        if let Some(descriptor) = self.realm.get_symbol_descriptor(object, symbol) {
            if descriptor.is_accessor() {
                return match descriptor.setter {
                    Some(setter) => {
                        self.call_with_this(dom, setter, &[value], JsValue::Object(object))?;
                        Ok(())
                    }
                    None => Self::failed_set(strict, "symbol property"),
                };
            }
            // An inherited non-writable data property blocks creating an own one
            // (ECMA-262 10.1.9.2 OrdinarySetWithOwnDescriptor).
            if !descriptor.writable {
                return Self::failed_set(strict, "symbol property");
            }
        }
        // A non-extensible object takes no new own property.
        if !self.realm.is_extensible(object) {
            return Self::failed_set(strict, "symbol property");
        }
        self.realm
            .define_symbol_property(object, symbol, PropertyDescriptor::data(value));
        Ok(())
    }

    /// ECMA-262 [[Set]] with a receiver distinct from the lookup start
    /// object: update an own data property, invoke an inherited setter, or
    /// create a fresh own data property (sloppy mode: a getter-only
    /// inherited accessor silently ignores the write).
    pub(super) fn set_value(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        key: &str,
        value: JsValue,
    ) -> Result<(), JsError> {
        // A failed [[Set]] (an accessor without a setter, or a refused write)
        // throws only in strict mode code (PutValue, ECMA-262 6.2.5.6).
        let strict = self.code_is_strict();
        // An own writable data property is the common `obj.field = value`
        // case: write it in place without a descriptor clone, a prototype walk
        // or a second property lookup.
        let value = match self.realm.try_set_own_data(object, key, value) {
            Ok(()) => return Ok(()),
            Err(value) => value,
        };
        if let Some(own) = self.realm.own_property(object, key) {
            if own.is_accessor() {
                return match own.setter {
                    Some(setter) => {
                        self.call_with_this(dom, setter, &[value], JsValue::Object(object))?;
                        Ok(())
                    }
                    None => Self::failed_set(strict, key),
                };
            }
            if !self.realm.set_property_str(object, key, value) {
                return Self::failed_set(strict, key);
            }
            return Ok(());
        }
        // The existing own-data and own-accessor fast paths stay above this
        // guard. Only a missing own key can reach a prototype's Proxy [[Set]].
        if self.realm.has_proxy_objects()
            && let Some(proxy) = self.inherited_set_proxy(object, key)
        {
            let name = PropertyName::String(key.to_owned());
            return if self.proxy_set_property(dom, proxy, &name, value, JsValue::Object(object))? {
                Ok(())
            } else {
                Self::failed_set(strict, key)
            };
        }
        if self.realm.has_typed_arrays() {
            match self.realm.inherited_typed_key(object, key) {
                TypedKey::Invalid => return Ok(()),
                TypedKey::Element(_) => {
                    // A valid inherited element is a writable data descriptor.
                    // Define on the receiver without converting the value or
                    // invoking an accessor beyond the typed array.
                    let name = PropertyName::String(key.to_owned());
                    return if self.set_property_checked(dom, object, &name, value)? {
                        Ok(())
                    } else {
                        Self::failed_set(strict, key)
                    };
                }
                TypedKey::Ordinary => {}
            }
        }
        if let Some(descriptor) = self.realm.get_descriptor(object, key) {
            if descriptor.is_accessor() {
                return match descriptor.setter {
                    Some(setter) => {
                        self.call_with_this(dom, setter, &[value], JsValue::Object(object))?;
                        Ok(())
                    }
                    None => Self::failed_set(strict, key),
                };
            }
            if !descriptor.writable {
                return Self::failed_set(strict, key);
            }
        }
        if !self.realm.set_property(object, key.to_owned(), value) {
            return Self::failed_set(strict, key);
        }
        Ok(())
    }

    /// The outcome of a refused [[Set]] of `key`: a `TypeError` in strict mode
    /// code, and otherwise nothing, since the write is silently ignored.
    fn failed_set(strict: bool, key: &str) -> Result<(), JsError> {
        if strict {
            return Err(JsError::type_error(format!(
                "property {key:?} is not writable"
            )));
        }
        Ok(())
    }

    /// ECMA-262 `ToNumeric` (7.1.3): the primitive a numeric operator works
    /// on, which is a `BigInt` or a Number. The hint is `number`, as the spec
    /// requests for every numeric operator.
    pub(super) fn to_numeric_value(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<JsValue, JsError> {
        // A primitive needs no `ToPrimitive`; numbers and BigInts are already
        // the `ToNumeric` result, which is the common case in numeric loops.
        match value {
            JsValue::Number(_) | JsValue::BigInt(_) => return Ok(value.clone()),
            JsValue::Object(_) => {}
            primitive => return Ok(JsValue::Number(to_number(primitive)?)),
        }
        match self.to_primitive_with_hint(dom, value.clone(), PrimitiveHint::Number)? {
            primitive @ JsValue::BigInt(_) => Ok(primitive),
            primitive => Ok(JsValue::Number(to_number(&primitive)?)),
        }
    }

    /// `Number(value)` (ECMA-262 21.1.1.1): `ToNumeric`, then a `BigInt` becomes
    /// the Number nearest its value. Unlike `ToNumber`, this accepts a `BigInt`.
    pub(super) fn number_conversion(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<f64, JsError> {
        match self.to_numeric_value(dom, value)? {
            JsValue::BigInt(number) => Ok(number.to_f64()),
            primitive => to_number(&primitive),
        }
    }

    /// ECMA-262 `ToNumber` for values that may be objects: run `ToPrimitive`
    /// (number hint) so user-defined `valueOf`/`toString` participate, then
    /// apply the primitive conversion.
    pub(super) fn to_number_value(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<f64, JsError> {
        if matches!(value, JsValue::Object(_)) {
            let primitive =
                self.to_primitive_with_hint(dom, value.clone(), PrimitiveHint::Number)?;
            return to_number(&primitive);
        }
        to_number(value)
    }

    /// `ToIntegerOrInfinity` for an optional position argument, where an absent
    /// argument and `undefined` both read as 0.
    pub(super) fn optional_integer_value(
        &mut self,
        dom: &mut Dom,
        value: Option<&JsValue>,
    ) -> Result<f64, JsError> {
        match value {
            None | Some(JsValue::Undefined) => Ok(0.0),
            Some(other) => self.to_integer_value(dom, other),
        }
    }

    /// ECMA-262 `ToIntegerOrInfinity` for a value that may be an object, so a
    /// built-in's index or count argument can carry a `valueOf`.
    pub(super) fn to_integer_value(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<f64, JsError> {
        let number = self.to_number_value(dom, value)?;
        Ok(super::convert::integer_or_infinity(number))
    }

    /// ECMA-262 `ToLength` for a value that may be an object. A length at or
    /// below zero is `+0`, which `clamp` alone would leave as `-0`.
    pub(super) fn to_length_value(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<f64, JsError> {
        let integer = self.to_integer_value(dom, value)?;
        Ok(if integer <= 0.0 {
            0.0
        } else {
            integer.min(9_007_199_254_740_991.0)
        })
    }

    /// ECMA-262 `ToInt32` for a value that may be an object, so an operand
    /// such as `parseInt`'s radix can carry a `valueOf`.
    pub(super) fn to_int32_value(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<i32, JsError> {
        let number = self.to_number_value(dom, value)?;
        Ok(super::convert::uint32_of_number(number) as i32)
    }

    /// ECMA-262 7.1.19 `ToPropertyKey` for an evaluated key: an object runs
    /// `ToPrimitive` with the string hint first, so a symbol wrapper addresses
    /// the symbol it wraps and `[1, 2]` names `"1,2"`. Symbols and strings come
    /// back unchanged; any other object becomes its primitive's string key.
    pub(super) fn to_property_key_value(
        &mut self,
        dom: &mut Dom,
        value: JsValue,
    ) -> Result<JsValue, JsError> {
        if !matches!(value, JsValue::Object(_)) {
            return Ok(value);
        }
        match self.to_primitive_with_hint(dom, value, PrimitiveHint::String)? {
            symbol @ JsValue::Symbol(_) => Ok(symbol),
            primitive => Ok(JsValue::String(primitive.to_js_string())),
        }
    }

    /// ECMA-262 `ToString` for values that may be objects: run `ToPrimitive`
    /// (string hint) so user-defined `toString`/`valueOf` participate, the
    /// way real-world code and polyfills (`String(obj)`) expect.
    pub(super) fn to_string_value(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<JsString, JsError> {
        // A primitive needs no `ToPrimitive`; this avoids the generic call in
        // every string conversion of a number or boolean.
        if let JsValue::String(text) = value {
            return Ok(text.clone());
        }
        if matches!(value, JsValue::Symbol(_)) {
            return Err(JsError::type_error(
                "Cannot convert a Symbol value to a string",
            ));
        }
        if !matches!(value, JsValue::Object(_)) {
            return Ok(value.to_js_string());
        }
        let primitive = self.to_primitive_with_hint(dom, value.clone(), PrimitiveHint::String)?;
        // ECMA-262 7.1.17 ToString: a Symbol has no string conversion.
        if matches!(primitive, JsValue::Symbol(_)) {
            return Err(JsError::type_error(
                "Cannot convert a Symbol value to a string",
            ));
        }
        // The trace is for objects only, so a primitive does not pay for an
        // environment lookup on every conversion.
        if let JsValue::Object(object) = value
            && std::env::var_os("RENDER_TRACE_STRING").is_some()
        {
            let tag = self
                .realm
                .get_symbol_descriptor(*object, &JsSymbol::well_known("@@toStringTag"))
                .map(|descriptor| descriptor.value.to_js_string());
            eprintln!(
                "TRACE String(obj) -> {:?} tag={tag:?}",
                primitive.to_js_string()
            );
        }
        Ok(primitive.to_js_string())
    }

    /// `ToString` of one template substitution (ECMA-262 13.2.8.6): an object
    /// takes the string hint, and a `Symbol` is a `TypeError`.
    fn template_substitution_text(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<JsString, JsError> {
        match value {
            JsValue::Symbol(_) => Err(JsError::type_error(
                "Cannot convert a Symbol value to a string",
            )),
            JsValue::Object(_) => self.to_string_value(dom, value),
            other => Ok(other.to_js_string()),
        }
    }

    pub(super) fn to_primitive_with_hint(
        &mut self,
        dom: &mut Dom,
        value: JsValue,
        hint: PrimitiveHint,
    ) -> Result<JsValue, JsError> {
        let JsValue::Object(object) = value else {
            return Ok(value);
        };
        // Arrays are ordinary for ToPrimitive too. Their own or inherited
        // @@toPrimitive, valueOf, toString, and join hooks remain observable.
        // Cycle detection belongs to the actual Array.prototype.join call,
        // not a shortcut that would skip a user-defined conversion method.
        // An exotic `Symbol.toPrimitive` method gets first refusal, called
        // with the coercion hint; a primitive result short-circuits. The method
        // is read with [[Get]]: an accessor is run as its getter, with the object
        // as receiver, and the getter's result is the method.
        let exotic_method =
            self.get_symbol_value(dom, object, &JsSymbol::well_known("@@toPrimitive"))?;
        // ECMA-262 7.1.1 `GetMethod`: `undefined` and `null` mean there is no
        // exotic method, and any other value must be callable or the
        // conversion throws.
        match exotic_method {
            JsValue::Undefined | JsValue::Null => {}
            JsValue::Object(method) if Self::is_callable_object(method, &self.realm) => {
                let invoked = self.call_with_this(
                    dom,
                    method,
                    &[JsValue::String((hint.name().to_owned()).into())],
                    JsValue::Object(object),
                )?;
                if !matches!(invoked, JsValue::Object(_)) {
                    return Ok(invoked);
                }
                return Err(JsError::type_error(
                    "Cannot convert object to primitive value",
                ));
            }
            _ => {
                return Err(JsError::type_error("Symbol.toPrimitive is not a function"));
            }
        }
        // OrdinaryToPrimitive: `number` tries valueOf then toString; `string`
        // reverses the order; `default` follows the number order.
        let method_order: [&str; 2] = if hint == PrimitiveHint::String {
            ["toString", "valueOf"]
        } else {
            ["valueOf", "toString"]
        };
        for method in method_order {
            let JsValue::Object(callable) = self.get_member(dom, object, method)? else {
                continue;
            };
            if !Self::is_callable_object(callable, &self.realm) {
                continue;
            }
            let result = self.call_with_this(dom, callable, &[], JsValue::Object(object))?;
            if !matches!(result, JsValue::Object(_)) {
                return Ok(result);
            }
        }
        // OrdinaryToPrimitive has no primitive left to return for an ordinary
        // object (ECMA-262 7.1.1.1), so the conversion throws. A host object
        // without a usable `valueOf`/`toString` keeps the ordinary object string
        // representation, so string concatenation and URL/logging code do not
        // abort on an incomplete platform object.
        if matches!(
            self.realm.host_ref(object),
            Some(
                ObjectHost::Ordinary
                    | ObjectHost::TypedArray { .. }
                    | ObjectHost::SymbolInstance(_)
            ) | None
        ) {
            return Err(JsError::type_error(
                "Cannot convert object to primitive value",
            ));
        }
        Ok(JsValue::String(("[object Object]".to_owned()).into()))
    }

    /// `` tag`...${...}` ``: resolves the tag, creates the template object,
    /// evaluates the substitutions and calls the tag. The tag and receiver are
    /// pinned across the substitutions, which may collect garbage.
    fn evaluate_tagged_template(
        &mut self,
        dom: &mut Dom,
        tag: &Expr,
        site: &std::sync::Arc<()>,
        quasis: &[(Option<JsString>, JsString)],
        expressions: &[Expr],
    ) -> Result<JsValue, JsError> {
        // §13.3.11: the tag is resolved first, then the template object is
        // created, then the substitutions run left to right, and only then is
        // the tag called with all of them.
        let roots = self.transient_roots.len();
        let result = (|| {
            let (callee_value, receiver) = self.call_reference(dom, tag)?;
            for value in [&callee_value, &receiver] {
                if let JsValue::Object(object) = value {
                    self.transient_roots.push(*object);
                }
            }
            let template = self.get_template_object(dom, site, quasis)?;
            self.transient_roots.push(template);
            let mut values = Vec::with_capacity(expressions.len() + 1);
            values.push(JsValue::Object(template));
            for expression in expressions {
                self.evaluate_argument(dom, expression, &mut values)?;
            }
            let callee = Self::callable_callee(&callee_value, tag)?;
            self.call_with_this(dom, callee, &values, receiver)
        })();
        self.transient_roots.truncate(roots);
        result
    }

    /// `new C(...)`: resolves the constructor, evaluates the arguments and
    /// constructs. The constructor is pinned across the argument evaluation:
    /// `new (function () { ... })(expensive())` has no other reference to it,
    /// and a collection there must not sweep it.
    fn evaluate_new(
        &mut self,
        dom: &mut Dom,
        constructor_expr: &Expr,
        arguments: &[Expr],
        offset: usize,
    ) -> Result<JsValue, JsError> {
        // EvaluateNew evaluates and pins the original constructor value,
        // then evaluates every argument before checking IsConstructor.
        let evaluated = self.evaluate(dom, constructor_expr)?;
        let roots = self.transient_roots.len();
        self.pin_value(&evaluated);
        let result = self.evaluate_new_with_pinned_constructor(
            dom,
            &evaluated,
            constructor_expr,
            arguments,
            offset,
        );
        self.transient_roots.truncate(roots);
        result
    }

    fn evaluate_new_with_pinned_constructor(
        &mut self,
        dom: &mut Dom,
        evaluated: &JsValue,
        constructor_expr: &Expr,
        arguments: &[Expr],
        offset: usize,
    ) -> Result<JsValue, JsError> {
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments {
            self.evaluate_argument(dom, argument, &mut values)?;
        }
        let JsValue::Object(constructor) = evaluated else {
            return Err(JsError::type_error(format!(
                "{} is not a constructor",
                evaluated.to_js_string()
            ))
            .at_offset(offset));
        };
        let constructed = self.construct(dom, *constructor, &values);
        constructed.map_err(|error| self.locate_error(error, offset, constructor_expr))
    }

    /// Adds the source offset of the call or `new` expression to a Type
    /// error, so a bundle failure maps to its byte position. A thrown error
    /// object keeps its stack; only its `message` gains the suffix.
    fn locate_error(&mut self, error: JsError, offset: usize, callee: &Expr) -> JsError {
        // The optional-chain sentinel is internal control flow, not a script
        // error: annotating it would replace the flag the `?.` handler tests.
        if error.is_optional_short_circuit() {
            return error;
        }
        // The innermost call site wins (`at_offset` keeps the first span).
        let error = error.at_offset(offset);
        if !matches!(error.kind(), JsErrorKind::Type | JsErrorKind::Throw) {
            return error;
        }
        // Adding the call site to the message itself is a debug facility: it
        // changes what script sees in `error.message`, so it stays behind the
        // same flag that labels stack frames.
        if !Self::frame_offsets_enabled() {
            return error;
        }
        let detail = match error.thrown_value() {
            Some(JsValue::Object(object)) => self
                .realm
                .get_property(*object, "message")
                .map(|value| value.to_js_string().to_lossy())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| error.message().to_owned()),
            _ => error.message().to_owned(),
        };
        let annotated = format!(
            "{detail} (call {} at byte {offset})",
            Self::call_site_label(callee)
        );
        if let Some(JsValue::Object(object)) = error.thrown_value() {
            let object = *object;
            self.realm.set_property(
                object,
                "message".to_owned(),
                JsValue::String(annotated.into()),
            );
            return error;
        }
        JsError::new(JsErrorKind::Type, annotated, Some(offset))
    }

    /// A short source-level name for a call target, for diagnostics:
    /// `ke`, `.shim`, `function named`, `<arrow>`.
    fn call_site_label(expression: &Expr) -> String {
        match expression {
            Expr::Identifier(name) => name.clone(),
            Expr::Member { property, .. } => format!(".{property}"),
            Expr::PrivateMember { name, .. } => format!(".{name}"),
            Expr::ComputedMember { .. } => "[...]".to_owned(),
            Expr::OptionalGuard(inner) | Expr::OptionalChain(inner) => Self::call_site_label(inner),
            Expr::Function {
                name: Some(name), ..
            } => format!("function {name}"),
            Expr::Function { .. } => "<function>".to_owned(),
            Expr::Arrow { .. } => "<arrow>".to_owned(),
            Expr::Call { .. } => "<call result>".to_owned(),
            _ => "<expression>".to_owned(),
        }
    }

    pub(super) fn evaluate_call(
        &mut self,
        dom: &mut Dom,
        callee: &Expr,
        arguments: &[Expr],
        strict: bool,
    ) -> Result<JsValue, JsError> {
        // The argument values are reachable only from this frame until the call
        // runs, so they stay pinned across the evaluation of later arguments and
        // the call itself.
        let roots = self.transient_roots.len();
        let result = self.evaluate_call_with_pinned_arguments(dom, callee, arguments, strict);
        self.transient_roots.truncate(roots);
        result
    }

    fn evaluate_call_with_pinned_arguments(
        &mut self,
        dom: &mut Dom,
        callee: &Expr,
        arguments: &[Expr],
        strict: bool,
    ) -> Result<JsValue, JsError> {
        let (callee_value, receiver) = self.call_reference(dom, callee)?;
        // The callee is often a freshly allocated function expression and the
        // receiver can be a temporary object literal; both are reachable only
        // from this frame until the call runs. Evaluating the arguments may
        // collect garbage, so pin them exactly like the argument values.
        for value in [&callee_value, &receiver] {
            if let JsValue::Object(object) = value {
                self.transient_roots.push(*object);
            }
        }
        let direct_eval = matches!(callee, Expr::Identifier(name) if name == "eval");
        let no_spread = arguments
            .iter()
            .all(|argument| !matches!(argument, Expr::Spread(_)));
        if no_spread && arguments.len() <= 4 {
            // Most calls pass zero to two arguments. A four-slot stack array
            // saves a heap allocation on every one of them; the spread path
            // still builds a growable vector because its length is dynamic.
            let mut values = [
                JsValue::Undefined,
                JsValue::Undefined,
                JsValue::Undefined,
                JsValue::Undefined,
            ];
            for (index, argument) in arguments.iter().enumerate() {
                let value = self.evaluate(dom, argument)?;
                if let JsValue::Object(object) = &value {
                    self.transient_roots.push(*object);
                }
                values[index] = value;
            }
            let slice = &values[..arguments.len()];
            let callee_object = Self::callable_callee(&callee_value, callee)?;
            if direct_eval && self.is_intrinsic_eval(callee_object) {
                let Some(argument) = slice.first().cloned() else {
                    return Ok(JsValue::Undefined);
                };
                return self.perform_eval(dom, argument, strict, true);
            }
            return self.call_with_this(dom, callee_object, slice, receiver);
        }
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments {
            self.evaluate_argument(dom, argument, &mut values)?;
        }
        let callee_object = Self::callable_callee(&callee_value, callee)?;
        // ECMA-262 13.3.6.1: a call of the intrinsic `eval` through a bare
        // identifier is a direct eval, which runs in the caller's scope.
        if direct_eval && self.is_intrinsic_eval(callee_object) {
            let Some(argument) = values.first().cloned() else {
                return Ok(JsValue::Undefined);
            };
            return self.perform_eval(dom, argument, strict, true);
        }
        self.call_with_this(dom, callee_object, &values, receiver)
    }

    /// Resolve the callee of a call expression to the callable to invoke plus
    /// the receiver `this` will see. Shared with `Expr::TaggedTemplate`, whose
    /// argument list is already-built values rather than expressions.
    ///
    /// `None` is the engine's documented lenient path for a callee that is not
    /// a function at all: a nullish or primitive callee makes the whole
    /// expression evaluate to `undefined` without evaluating its arguments.
    /// Resolves the callee of a call. `None` is returned only for an optional
    /// call (`f?.()`) whose callee is nullish, which short-circuits the chain.
    /// Every other callee that is not callable is a `TypeError` (ECMA-262
    /// 13.3.6.1), including `undefined` and `null`.
    pub(super) fn resolve_call_target(
        &mut self,
        dom: &mut Dom,
        callee: &Expr,
        optional: bool,
    ) -> Result<Option<(JsValue, JsValue)>, JsError> {
        let (callee_value, receiver) = match callee {
            // Parentheses terminate optional propagation, but do not discard
            // a successful property reference: (o?.m)() must retain o as this.
            Expr::OptionalChain(inner) => match self.resolve_call_target(dom, inner, false) {
                Ok(Some((value, receiver))) => (value, receiver),
                Ok(None) => (JsValue::Undefined, JsValue::Undefined),
                Err(error) if error.is_optional_short_circuit() => {
                    (JsValue::Undefined, JsValue::Undefined)
                }
                Err(error) => return Err(error),
            },
            // `f?.()` / `o.m?.()`: resolve the inner callee with its receiver;
            // a callee that is nullish ends the whole chain.
            Expr::OptionalGuard(inner) => {
                return match self.resolve_call_target(dom, inner, true)? {
                    Some(target) => Ok(Some(target)),
                    None => Err(JsError::optional_short_circuit()),
                };
            }
            Expr::SuperMember { property, .. } => {
                let value = self.read_super_property(dom, property)?;
                let receiver = self.current_this()?;
                (value, receiver)
            }
            Expr::SuperComputedMember { property, .. } => {
                let (base, receiver, key) = self.super_computed_parts(dom, property)?;
                let value = match self.property_name_of(dom, key)? {
                    PropertyName::Symbol(symbol) => {
                        self.read_super_symbol(dom, base, receiver.clone(), &symbol)?
                    }
                    PropertyName::String(name) => {
                        self.read_from_base(dom, base, &name, receiver.clone())?
                    }
                };
                (value, receiver)
            }
            Expr::PrivateMember { object, name, .. } => {
                let receiver = self.evaluate(dom, object)?;
                let value = self.read_private(dom, &receiver, name)?;
                (value, receiver)
            }
            Expr::Member {
                object,
                property,
                offset,
            } => {
                let receiver = self.evaluate(dom, object)?;
                if matches!(receiver, JsValue::Null | JsValue::Undefined) {
                    // ECMA-262 13.3.3: a nullish base is a TypeError, not the
                    // optional-call short circuit.
                    return Err(JsError::type_error(format!(
                        "Cannot read properties of {} (reading '{}')",
                        if matches!(receiver, JsValue::Null) {
                            "null"
                        } else {
                            "undefined"
                        },
                        property.trim_start_matches('.')
                    ))
                    .at_offset(*offset));
                }
                let callee = match &receiver {
                    JsValue::Object(object) => self.get_member(dom, *object, property)?,
                    _ => self.get_primitive_member(dom, &receiver, property)?,
                };
                (callee, receiver)
            }
            Expr::ComputedMember {
                object,
                property,
                offset,
            } => {
                let receiver = self.evaluate(dom, object)?;
                if matches!(receiver, JsValue::Null | JsValue::Undefined) {
                    // The property expression is evaluated before the nullish
                    // check (ECMA-262 13.3.3).
                    let key_value = self.evaluate(dom, property)?;
                    return Err(JsError::type_error(format!(
                        "Cannot read properties of {} (reading '{}')",
                        if matches!(receiver, JsValue::Null) {
                            "null"
                        } else {
                            "undefined"
                        },
                        key_value.to_js_string().to_lossy()
                    ))
                    .at_offset(*offset));
                }
                let roots = self.transient_roots.len();
                self.pin_value(&receiver);
                let result = (|| {
                    let key_value = self.evaluate(dom, property)?;
                    self.pin_value(&key_value);
                    if let Some(index) = number_as_array_index(&key_value)
                        && let JsValue::Object(object) = &receiver
                        && let Some(value) = self.realm.dense_array_data(*object, index as usize)
                    {
                        if optional && matches!(value, JsValue::Undefined | JsValue::Null) {
                            return Ok(None);
                        }
                        return Ok(Some((value, receiver)));
                    }
                    let key_value = self.to_property_key_value(dom, key_value)?;
                    let key = match key_value {
                        JsValue::Symbol(symbol) => {
                            let object = self.coerce_member_base(&receiver, "[Symbol]")?;
                            let callee = self.get_symbol_value(dom, object, &symbol)?;
                            if optional && matches!(callee, JsValue::Undefined | JsValue::Null) {
                                return Ok(None);
                            }
                            return Ok(Some((callee, receiver)));
                        }
                        JsValue::String(key) => key,
                        other => other.to_js_string(),
                    };
                    let callee = match &receiver {
                        JsValue::Object(object) => {
                            key.with_key(|key| self.get_member(dom, *object, key))?
                        }
                        _ => key.with_key(|key| self.get_primitive_member(dom, &receiver, key))?,
                    };
                    if optional && matches!(callee, JsValue::Undefined | JsValue::Null) {
                        return Ok(None);
                    }
                    Ok(Some((callee, receiver)))
                })();
                self.transient_roots.truncate(roots);
                return result;
            }
            Expr::Identifier(name) => {
                // One pass resolves the binding and the record it lives in, so
                // a call does not walk the scope chain twice (the receiver
                // matters only for a `with` record, ECMA-262 9.1.1.2.7).
                let (value, scope) = self.lookup_binding_reference(dom, name)?;
                let receiver = match scope.and_then(|depth| self.with_object_at(depth)) {
                    Some(object) => JsValue::Object(object),
                    None => JsValue::Undefined,
                };
                (value, receiver)
            }
            _ => (self.evaluate(dom, callee)?, JsValue::Undefined),
        };
        if optional && matches!(callee_value, JsValue::Undefined | JsValue::Null) {
            return Ok(None);
        }
        Ok(Some((callee_value, receiver)))
    }

    /// The callee value and receiver of a call that is not optional. Only an
    /// optional call yields no reference, so here one is always present.
    fn call_reference(
        &mut self,
        dom: &mut Dom,
        callee: &Expr,
    ) -> Result<(JsValue, JsValue), JsError> {
        self.resolve_call_target(dom, callee, false)?
            .ok_or_else(|| JsError::type_error("value of callee is undefined or not callable"))
    }

    /// The object a call invokes. This runs after the arguments are evaluated,
    /// because ECMA-262 13.3.6.1 checks callability last.
    fn callable_callee(value: &JsValue, callee: &Expr) -> Result<ObjectId, JsError> {
        match value {
            JsValue::Object(object) => Ok(*object),
            _ => Err(JsError::type_error(format!(
                "value of callee{} is undefined or not callable",
                Self::callee_label(callee)
            ))),
        }
    }

    fn callee_label(callee: &Expr) -> String {
        match callee {
            Expr::Member { property, .. } => format!(".{property}"),
            Expr::ComputedMember { .. } => "[]".to_owned(),
            Expr::SuperMember { property, .. } => format!(".{property}"),
            Expr::SuperComputedMember { .. } => "[]".to_owned(),
            Expr::PrivateMember { name, .. } => format!(".#{name}"),
            _ => String::new(),
        }
    }

    /// ECMA-262 `GetTemplateObject`: a realm memoizes one frozen array for
    /// each parsed template literal, never for the textual value or tag
    /// function. The raw array is frozen too. A fresh site allocates only
    /// twice; repeated execution does no element allocation or freezing.
    fn get_template_object(
        &mut self,
        dom: &mut Dom,
        site: &std::sync::Arc<()>,
        quasis: &[(Option<JsString>, JsString)],
    ) -> Result<ObjectId, JsError> {
        if let Some(template) = self.realm.template_object(site) {
            return Ok(template);
        }
        self.ensure_heap_capacity(2)?;
        let raw_object = self.realm.create_array();
        self.transient_roots.push(raw_object);
        self.realm.store_array_elements(
            raw_object,
            quasis
                .iter()
                .map(|(_, raw)| Some(JsValue::String(raw.clone()))),
        );
        let template = self.realm.create_array();
        self.transient_roots.push(template);
        self.realm.store_array_elements(
            template,
            quasis.iter().map(|(cooked, _)| {
                Some(
                    cooked
                        .as_ref()
                        .map_or(JsValue::Undefined, |text| JsValue::String(text.clone())),
                )
            }),
        );
        // These are fresh ordinary arrays, so no user-visible hooks can
        // interpose while defining their own properties or freezing them.
        self.set_integrity_level(dom, raw_object, true)?;
        let defined = self.realm.define_property(
            template,
            "raw",
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Object(raw_object),
                writable: false,
                getter: None,
                setter: None,
                enumerable: false,
                configurable: false,
            },
        );
        debug_assert!(defined, "fresh template receives its raw property");
        self.set_integrity_level(dom, template, true)?;
        self.realm.cache_template_object(site, template);
        Ok(template)
    }

    /// ECMA-262 8.4.5 `NamedEvaluation`. An anonymous function, arrow or class
    /// that is the whole value of a named binding, assignment or default takes
    /// that name. Any other expression is evaluated as usual.
    pub(super) fn evaluate_named(
        &mut self,
        dom: &mut Dom,
        expression: &Expr,
        name: &str,
    ) -> Result<JsValue, JsError> {
        let name = binding_function_name(name);
        match expression {
            Expr::Function {
                name: None,
                parameters,
                body,
                kind,
                strict,
                source,
                ..
            } => {
                let value = self.create_function(Some(name), parameters, body, *kind, *strict)?;
                self.attach_function_source(&value, source);
                Ok(value)
            }
            Expr::Arrow {
                parameters,
                body,
                is_async,
                strict,
                source,
                ..
            } => {
                let value =
                    self.create_arrow_function(Some(name), parameters, body, *is_async, *strict)?;
                self.attach_function_source(&value, source);
                Ok(value)
            }
            Expr::Class {
                name: None,
                super_class,
                elements,
                source,
                ..
            } => {
                let value = self.evaluate_anonymous_class_named(
                    dom,
                    name,
                    super_class.as_deref(),
                    elements,
                )?;
                self.attach_function_source(&value, source);
                Ok(value)
            }
            _ => self.evaluate(dom, expression),
        }
    }

    pub(super) fn evaluate_function_expression(
        &mut self,
        name: Option<&str>,
        parameters: &[String],
        body: &crate::parser::FunctionBody,
        kind: FunctionKind,
        strict: bool,
    ) -> Result<JsValue, JsError> {
        let Some(name) = name else {
            return self.create_user_function(parameters, body, kind, strict);
        };
        self.environment
            .push(Rc::new(RefCell::new(EnvironmentRecord::default())));
        let result = (|| {
            self.create_binding(name, VariableKind::FunctionName, false, JsValue::Undefined)?;
            let value = self.create_function(Some(name), parameters, body, kind, strict)?;
            self.initialize_declared_binding(name, value.clone(), VariableKind::FunctionName)?;
            Ok(value)
        })();
        self.environment.pop();
        result
    }

    pub(super) fn evaluate_object_literal(
        &mut self,
        dom: &mut Dom,
        properties: &[ObjectProperty],
    ) -> Result<JsValue, JsError> {
        // Evaluating a later member can allocate and collect garbage while
        // earlier members are only reachable through this partial object.
        // Root it for the whole literal, and release the root on every exit.
        let pinned = self.transient_roots.len();
        let result = self.evaluate_object_literal_inner(dom, properties);
        self.transient_roots.truncate(pinned);
        result
    }

    fn evaluate_object_literal_inner(
        &mut self,
        dom: &mut Dom,
        properties: &[ObjectProperty],
    ) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(1)?;
        let object = self.realm.create_ordinary_object();
        self.transient_roots.push(object);
        for property in properties {
            if matches!(property.key, PropertyKey::Spread) {
                // CopyDataProperties(object, fromValue, « ») (ECMA-262 13.2.5.5): a
                // nullish source copies nothing, and any other value boxes first.
                let source = self.evaluate(dom, &property.value)?;
                if !matches!(source, JsValue::Null | JsValue::Undefined) {
                    let source = self.to_object(&source)?;
                    self.transient_roots.push(source);
                    self.copy_data_properties(dom, object, source, &[])?;
                }
                continue;
            }
            // A static property key is already in property-key text form, so
            // only a computed key has to run `ToPropertyKey` and allocate.
            let mut symbol_key = None;
            let mut computed_key = None;
            if let PropertyKey::Computed(expression) = &property.key {
                let computed = self.evaluate(dom, expression)?;
                match self.to_property_key_value(dom, computed)? {
                    JsValue::Symbol(symbol) => symbol_key = Some(symbol),
                    JsValue::String(text) => {
                        computed_key = Some(PropertyNameKey::from(text.to_key()));
                    }
                    other => {
                        computed_key = Some(PropertyNameKey::from(other.to_js_string().to_key()));
                    }
                }
            }
            let key_ref = match &property.key {
                PropertyKey::Static(key) => key.as_str(),
                PropertyKey::Computed(_) => {
                    computed_key.as_ref().map_or("", PropertyNameKey::as_str)
                }
                PropertyKey::Spread => unreachable!("spread property handled above"),
                PropertyKey::Private(_) => {
                    unreachable!("object literals cannot carry private names")
                }
            };
            let key_key = match &property.key {
                PropertyKey::Static(key) => key.clone(),
                PropertyKey::Computed(_) => computed_key
                    .clone()
                    .unwrap_or_else(|| PropertyNameKey::from("")),
                PropertyKey::Spread | PropertyKey::Private(_) => {
                    unreachable!("handled above")
                }
            };
            // ECMA-262 13.2.5.1 step 5.a: only the `__proto__: value` colon
            // member is special. A shorthand `{ __proto__ }`, a method
            // `{ __proto__() {} }`, an accessor, and the computed
            // `{ ["__proto__"]: v }` all install an ordinary own property.
            if matches!(&property.key, PropertyKey::Static(key) if key.as_str() == "__proto__")
                && property.accessor.is_none()
                && !property.shorthand
                && !property.method
            {
                let value = self.evaluate(dom, &property.value)?;
                let prototype = match value {
                    JsValue::Object(object) => Some(object),
                    JsValue::Null => None,
                    // Any other primitive leaves `[[Prototype]]` untouched.
                    _ => continue,
                };
                self.realm.set_prototype(object, prototype);
                continue;
            }
            // `PropertyName : AssignmentExpression` names an anonymous function,
            // arrow or class after its key (ECMA-262 13.2.5.5 step 7). Methods and
            // accessors arrive already named by the parser.
            let value = if property.accessor.is_none() && !property.method && !property.shorthand {
                if expression_takes_property_name(&property.value) {
                    let name = property_key_function_name(key_ref, symbol_key.as_ref());
                    self.evaluate_named(dom, &property.value, &name)?
                } else {
                    self.evaluate(dom, &property.value)?
                }
            } else if let Expr::Function {
                name,
                parameters,
                body,
                kind,
                strict,
                source,
                ..
            } = &property.value
            {
                // A method or accessor does not bind its own name in its body,
                // unlike a named function expression (ECMA-262 15.4). An accessor
                // is named `get ` or `set ` before its key (ECMA-262 15.4.5).
                let accessor_name = property.accessor.map(|accessor| {
                    let prefix = match accessor {
                        ObjectAccessorKind::Getter => "get ",
                        ObjectAccessorKind::Setter => "set ",
                    };
                    format!(
                        "{prefix}{}",
                        property_key_function_name(key_ref, symbol_key.as_ref())
                    )
                });
                // A computed method key is not known to the parser, so the method
                // is named by its property key (ECMA-262 15.4.4 SetFunctionName).
                let name = accessor_name
                    .or_else(|| name.clone())
                    .unwrap_or_else(|| property_key_function_name(key_ref, symbol_key.as_ref()));
                let value =
                    self.create_method(Some(name.as_str()), parameters, body, *kind, *strict)?;
                self.attach_function_source(&value, source);
                value
            } else {
                self.evaluate(dom, &property.value)?
            };
            if let JsValue::Object(value) = &value {
                self.transient_roots.push(*value);
            }
            if property.method || property.accessor.is_some() {
                self.set_method_home_object(&value, object);
            }
            if let Some(accessor) = property.accessor {
                // `{get x(){}}` / `{set x(v){}}`, and their symbol-keyed forms
                // `{get [s](){}}`, install accessor slots; a repeated member of
                // either kind extends the same descriptor.
                let function = match value {
                    JsValue::Object(function)
                        if JsRuntime::is_callable_object(function, &self.realm) =>
                    {
                        function
                    }
                    _ => return Err(JsError::type_error("object accessor must be a function")),
                };
                let existing = match &symbol_key {
                    Some(symbol) => self.realm.own_symbol_property(object, symbol),
                    None => self.realm.own_property(object, key_ref),
                };
                let (getter, setter) = match (accessor, existing) {
                    (ObjectAccessorKind::Getter, Some(existing)) => {
                        (Some(function), existing.setter)
                    }
                    (ObjectAccessorKind::Setter, Some(existing)) => {
                        (existing.getter, Some(function))
                    }
                    (ObjectAccessorKind::Getter, None) => (Some(function), None),
                    (ObjectAccessorKind::Setter, None) => (None, Some(function)),
                };
                let descriptor = PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Undefined,
                    writable: false,
                    getter,
                    setter,
                    enumerable: true,
                    configurable: true,
                };
                let defined = match &symbol_key {
                    Some(symbol) => self
                        .realm
                        .define_symbol_property(object, symbol, descriptor),
                    None => self.realm.define_property(object, key_key, descriptor),
                };
                if !defined {
                    return Err(JsError::type_error("could not define object accessor"));
                }
                continue;
            }
            if let Some(symbol) = symbol_key {
                if !self.realm.define_symbol_property(
                    object,
                    &symbol,
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value,
                        writable: true,
                        enumerable: true,
                        configurable: true,
                    },
                ) {
                    return Err(JsError::type_error("could not define symbol property"));
                }
                continue;
            }
            // CreateDataPropertyOrThrow (ECMA-262 7.3.7): a data property replaces an
            // accessor of the same name that the literal defined earlier, since those
            // are configurable.
            if !self
                .realm
                .define_property(object, key_key, PropertyDescriptor::data(value))
            {
                return Err(JsError::type_error("could not define object property"));
            }
        }
        Ok(JsValue::Object(object))
    }

    pub(super) fn create_object_rest(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
        excluded: &[PropertyName],
    ) -> Result<ObjectId, JsError> {
        if matches!(value, JsValue::Null | JsValue::Undefined) {
            return Ok(self.realm.create_ordinary_object());
        }
        // Object rest starts with `CopyDataProperties`, whose first step is
        // `ToObject`, so a primitive rest source boxes into its wrapper.
        let source = self.to_object(value)?;
        let root = self.transient_roots.len();
        self.transient_roots.push(source);
        let outcome = (|| {
            self.ensure_heap_capacity(1)?;
            let result = self.realm.create_ordinary_object();
            // Proxy traps and getters can call arbitrary JS, including GC,
            // before CopyDataProperties has completed.
            self.transient_roots.push(result);
            self.copy_data_properties(dom, result, source, excluded)?;
            Ok(result)
        })();
        self.transient_roots.truncate(root);
        outcome
    }

    /// `CopyDataProperties(target, source, excludedItems)` (ECMA-262 7.3.25). Each
    /// own key of `source` that `excluded` does not name is taken in
    /// `[[OwnPropertyKeys]]` order, and one that is enumerable under
    /// `[[GetOwnProperty]]` has its `Get` value defined on `target`. A proxy source
    /// answers through its traps, and a getter contributes its result.
    pub(super) fn copy_data_properties(
        &mut self,
        dom: &mut Dom,
        target: ObjectId,
        source: ObjectId,
        excluded: &[PropertyName],
    ) -> Result<(), JsError> {
        for key in self.own_property_keys(dom, source)? {
            if excluded.contains(&key) {
                continue;
            }
            let enumerable = self
                .own_descriptor(dom, source, &key)?
                .is_some_and(|descriptor| descriptor.enumerable);
            if !enumerable {
                continue;
            }
            let value = self.get_named_or_symbol(dom, source, &key)?;
            let defined = match key {
                PropertyName::String(name) => self.realm.set_property(target, name, value),
                PropertyName::Symbol(symbol) => self.realm.define_symbol_property(
                    target,
                    &symbol,
                    PropertyDescriptor::data(value),
                ),
            };
            if !defined {
                return Err(JsError::type_error("could not define object rest property"));
            }
        }
        Ok(())
    }

    pub(super) fn evaluate_array_literal(
        &mut self,
        dom: &mut Dom,
        elements: &[Expr],
    ) -> Result<JsValue, JsError> {
        // The array and its already-evaluated elements must survive garbage
        // collection triggered while later elements run.
        let pinned = self.transient_roots.len();
        let result = self.evaluate_array_literal_inner(dom, elements);
        self.transient_roots.truncate(pinned);
        result
    }

    fn evaluate_array_literal_inner(
        &mut self,
        dom: &mut Dom,
        elements: &[Expr],
    ) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(1)?;
        let object = self.realm.create_array();
        self.transient_roots.push(object);
        // Elements are stored in the rooted array as each one is evaluated, so
        // no per-element temporary vector or later copy is needed. An elision
        // leaves a `None` slot, so the hole has no property and reads through
        // the prototype chain like any other.
        let mut count = 0usize;
        for expression in elements {
            if matches!(expression, Expr::Elision) {
                self.realm.push_array_literal_element(object, None);
                count += 1;
                continue;
            }
            if let Expr::Spread(iterable) = expression {
                let iterable = self.evaluate(dom, iterable)?;
                let Some((iterator, next)) = self.get_iterator(dom, &iterable)? else {
                    return Err(JsError::type_error(format!(
                        "{} is not iterable",
                        describe_source(&iterable)
                    )));
                };
                let pinned = self.transient_roots.len();
                self.transient_roots.extend([iterator, next]);
                let outcome = (|| -> Result<(), JsError> {
                    while let Some(value) = self.iterator_next(dom, iterator, next)? {
                        self.realm.push_array_literal_element(object, Some(value));
                        count += 1;
                    }
                    Ok(())
                })();
                self.transient_roots.truncate(pinned);
                outcome?;
            } else {
                let value = self.evaluate(dom, expression)?;
                self.realm.push_array_literal_element(object, Some(value));
                count += 1;
            }
        }
        if u32::try_from(count).is_err() {
            return Err(JsError::resource(
                "array literal exceeds the supported u32 range",
            ));
        }
        self.realm.finish_array_literal(object);
        Ok(JsValue::Object(object))
    }

    /// Evaluate an argument into a native list. The caller's transient-root
    /// scope owns the list until the call/construct completes, including
    /// abrupt completion; each value is pinned before later arguments run.
    pub(super) fn evaluate_argument(
        &mut self,
        dom: &mut Dom,
        expression: &Expr,
        output: &mut Vec<JsValue>,
    ) -> Result<(), JsError> {
        let Expr::Spread(iterable) = expression else {
            let value = self.evaluate(dom, expression)?;
            self.pin_value(&value);
            output.push(value);
            return Ok(());
        };
        let iterable = self.evaluate(dom, iterable)?;
        let values = self.with_transient_roots(&[], |runtime| {
            runtime.pin_value(&iterable);
            runtime.iterate_values(dom, &iterable)
        })?;
        for value in values {
            self.pin_value(&value);
            output.push(value);
        }
        Ok(())
    }

    pub(super) fn evaluate_unary(
        &mut self,
        dom: &mut Dom,
        operator: UnaryOp,
        value: &JsValue,
    ) -> Result<JsValue, JsError> {
        match operator {
            UnaryOp::Not => Ok(JsValue::Boolean(!value.is_truthy())),
            UnaryOp::Typeof => Ok(JsValue::String(
                (match value {
                    JsValue::Undefined => "undefined",
                    JsValue::Object(object) if object.is_html_dda() => "undefined",
                    JsValue::Object(object) if Self::is_callable_object(*object, &self.realm) => {
                        "function"
                    }
                    JsValue::Null | JsValue::Object(_) => "object",
                    JsValue::Boolean(_) => "boolean",
                    JsValue::Number(_) => "number",
                    JsValue::BigInt(_) => "bigint",
                    JsValue::String(_) => "string",
                    JsValue::Symbol(_) => "symbol",
                }
                .to_owned())
                .into(),
            )),
            // Unary `+` is `ToNumber`, which throws for a BigInt; `-` and `~`
            // are `ToNumeric` and keep a BigInt operand a BigInt.
            UnaryOp::Plus => Ok(JsValue::Number(self.to_number_value(dom, value)?)),
            UnaryOp::Minus => match self.to_numeric_value(dom, value)? {
                JsValue::BigInt(number) => Ok(JsValue::BigInt(number.negate())),
                primitive => Ok(JsValue::Number(-to_number(&primitive)?)),
            },
            UnaryOp::BitwiseNot => match self.to_numeric_value(dom, value)? {
                JsValue::BigInt(number) => Ok(JsValue::BigInt(number.bit_not())),
                primitive => Ok(JsValue::Number(f64::from(!to_int32(&primitive)?))),
            },
            UnaryOp::Void => Ok(JsValue::Undefined),
            UnaryOp::Delete => unreachable!("delete evaluates an assignment reference"),
        }
    }

    pub(super) fn evaluate_binary(
        &mut self,
        dom: &mut Dom,
        operator: BinaryOp,
        left: &Expr,
        right: &Expr,
    ) -> Result<JsValue, JsError> {
        let left = self.evaluate(dom, left)?;
        if operator == BinaryOp::LogicalAnd && !left.is_truthy() {
            return Ok(left);
        }
        if operator == BinaryOp::LogicalOr && left.is_truthy() {
            return Ok(left);
        }
        if operator == BinaryOp::Nullish && !matches!(left, JsValue::Null | JsValue::Undefined) {
            return Ok(left);
        }
        let right = self.evaluate(dom, right)?;
        // Logical operators return one of their original operands. Applying
        // ToPrimitive here changes objects such as `globalThis` into
        // "[object Object]", which breaks feature detection patterns like
        // `typeof globalThis !== "undefined" && globalThis`.
        if matches!(
            operator,
            BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::Nullish
        ) {
            return Ok(right);
        }
        if operator == BinaryOp::Instanceof {
            return self.instanceof(dom, &left, &right).map(JsValue::Boolean);
        }
        if operator == BinaryOp::In {
            return self.property_in(dom, &left, &right).map(JsValue::Boolean);
        }
        self.binary_operation(dom, operator, left, right)
    }

    /// The value of `left op right` once both operands are evaluated. Binary
    /// expressions and compound assignment both come here, so `x op= y` and
    /// `x = x op y` cannot disagree. `+` converts with the default hint, as
    /// ECMA-262 13.15.3 requires, the relational operators with the number hint
    /// (13.10.1), and the other operators with `ToNumeric`.
    pub(super) fn binary_operation(
        &mut self,
        dom: &mut Dom,
        operator: BinaryOp,
        left: JsValue,
        right: JsValue,
    ) -> Result<JsValue, JsError> {
        // Numbers are already primitive and already the `ToNumeric` result, so
        // no conversion can run. Numeric loops are the interpreter's hottest
        // arithmetic case, and this skips the generic conversion calls.
        if matches!((&left, &right), (JsValue::Number(_), JsValue::Number(_))) {
            match operator {
                BinaryOp::Add
                | BinaryOp::Subtract
                | BinaryOp::Multiply
                | BinaryOp::Divide
                | BinaryOp::Remainder
                | BinaryOp::Exponentiate
                | BinaryOp::BitwiseAnd
                | BinaryOp::BitwiseXor
                | BinaryOp::BitwiseOr
                | BinaryOp::LeftShift
                | BinaryOp::RightShift
                | BinaryOp::UnsignedRightShift => {
                    return self.numeric_operation(operator, &left, &right);
                }
                BinaryOp::Less
                | BinaryOp::LessEqual
                | BinaryOp::Greater
                | BinaryOp::GreaterEqual => {
                    return relational_compare(operator, &left, &right).map(JsValue::Boolean);
                }
                _ => {}
            }
        }
        match operator {
            BinaryOp::StrictEqual => return Ok(JsValue::Boolean(strict_equal(&left, &right))),
            BinaryOp::StrictNotEqual => {
                return Ok(JsValue::Boolean(!strict_equal(&left, &right)));
            }
            BinaryOp::Equal => return Ok(JsValue::Boolean(self.loose_equal(dom, &left, &right)?)),
            BinaryOp::NotEqual => {
                return Ok(JsValue::Boolean(!self.loose_equal(dom, &left, &right)?));
            }
            BinaryOp::Instanceof => {
                return self.instanceof(dom, &left, &right).map(JsValue::Boolean);
            }
            BinaryOp::In => return self.property_in(dom, &left, &right).map(JsValue::Boolean),
            BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::Nullish => return Ok(right),
            BinaryOp::TemplateConcat => {
                let text = self.template_substitution_text(dom, &right)?;
                let left = match left {
                    JsValue::String(text) => text,
                    other => other.to_js_string(),
                };
                return Ok(JsValue::String(left.concat_owned(&text)));
            }
            BinaryOp::Less | BinaryOp::LessEqual | BinaryOp::Greater | BinaryOp::GreaterEqual => {
                // Only an object operand needs `ToPrimitive`; on primitives it
                // is the identity, and comparisons in loops are usually numeric.
                let (left, right) = if matches!(left, JsValue::Object(_))
                    || matches!(right, JsValue::Object(_))
                {
                    let left = self.to_primitive_with_hint(dom, left, PrimitiveHint::Number)?;
                    let right = self.to_primitive_with_hint(dom, right, PrimitiveHint::Number)?;
                    (left, right)
                } else {
                    (left, right)
                };
                return relational_compare(operator, &left, &right).map(JsValue::Boolean);
            }
            _ => {}
        }
        let (left, right) = if operator == BinaryOp::Add {
            let (left, right) =
                if matches!(left, JsValue::Object(_)) || matches!(right, JsValue::Object(_)) {
                    let left = self.to_primitive_with_hint(dom, left, PrimitiveHint::Default)?;
                    let right = self.to_primitive_with_hint(dom, right, PrimitiveHint::Default)?;
                    (left, right)
                } else {
                    (left, right)
                };
            if matches!(left, JsValue::String(_)) || matches!(right, JsValue::String(_)) {
                // StringAdd converts both operands with ToString, which throws
                // for a Symbol.
                if matches!(left, JsValue::Symbol(_)) || matches!(right, JsValue::Symbol(_)) {
                    return Err(JsError::type_error(
                        "Cannot convert a Symbol value to a string",
                    ));
                }
                // `+` on strings is §13.15.2 `StringAdd`, which concatenates
                // two code-unit sequences. Joining the units (rather than
                // rendering both sides as text) keeps a lone surrogate on each
                // side, so `'\uD83D' + '\uDE00'` equals `'\u{1F600}'`, and
                // `charAt(0) + charAt(1)` and
                // `String.fromCharCode(0xD83D) + String.fromCharCode(0xDE00)`
                // both answer the original pair. An operand that already is a
                // string moves its buffer instead of cloning the Arc twice.
                let left = match left {
                    JsValue::String(text) => text,
                    other => other.to_js_string(),
                };
                let right = match right {
                    JsValue::String(text) => text,
                    other => other.to_js_string(),
                };
                return Ok(JsValue::String(left.concat_owned(&right)));
            }
            (left, right)
        } else {
            (left, right)
        };
        let left = self.to_numeric_value(dom, &left)?;
        let right = self.to_numeric_value(dom, &right)?;
        self.numeric_operation(operator, &left, &right)
    }

    /// The numeric operators on two `ToNumeric` results. A `BigInt` operates
    /// only with another `BigInt` (ECMA-262 6.1.6.2), so the mixed pairing is a
    /// `TypeError` rather than a silent conversion.
    fn numeric_operation(
        &mut self,
        operator: BinaryOp,
        left: &JsValue,
        right: &JsValue,
    ) -> Result<JsValue, JsError> {
        match (left, right) {
            (JsValue::BigInt(left), JsValue::BigInt(right)) => {
                return self.bigint_binary_operation(operator, left, right);
            }
            (JsValue::BigInt(_), _) | (_, JsValue::BigInt(_)) => {
                return Err(JsError::type_error(
                    "Cannot mix BigInt and other types, use explicit conversions",
                ));
            }
            _ => {}
        }
        match operator {
            BinaryOp::Add => Ok(JsValue::Number(to_number(left)? + to_number(right)?)),
            BinaryOp::Subtract => Ok(JsValue::Number(to_number(left)? - to_number(right)?)),
            BinaryOp::Multiply => Ok(JsValue::Number(to_number(left)? * to_number(right)?)),
            BinaryOp::Exponentiate => Ok(JsValue::Number(number_exponentiate(
                to_number(left)?,
                to_number(right)?,
            ))),
            BinaryOp::Divide => Ok(JsValue::Number(to_number(left)? / to_number(right)?)),
            BinaryOp::Remainder => Ok(JsValue::Number(to_number(left)? % to_number(right)?)),
            BinaryOp::BitwiseAnd => bitwise_binary(left, right, |left, right| left & right),
            BinaryOp::BitwiseXor => bitwise_binary(left, right, |left, right| left ^ right),
            BinaryOp::BitwiseOr => bitwise_binary(left, right, |left, right| left | right),
            BinaryOp::LeftShift => shift_left(left, right),
            BinaryOp::RightShift => shift_right(left, right),
            BinaryOp::UnsignedRightShift => unsigned_shift_right(left, right),
            _ => unreachable!("operator is handled before numeric conversion"),
        }
    }

    /// ECMA-262 7.2.14 `IsLooselyEqual`. An object compared with a string, number,
    /// boolean, bigint or symbol is converted with `ToPrimitive` (default hint), so
    /// `valueOf` and `toString` take part. An object is never loosely equal to
    /// `null` or `undefined`, except the host-only Annex B `[[IsHTMLDDA]]` slot.
    pub(super) fn loose_equal(
        &mut self,
        dom: &mut Dom,
        left: &JsValue,
        right: &JsValue,
    ) -> Result<bool, JsError> {
        match (left, right) {
            (JsValue::Object(_), JsValue::Object(_)) => abstract_equal(left, right),
            (JsValue::Object(object), JsValue::Null | JsValue::Undefined)
            | (JsValue::Null | JsValue::Undefined, JsValue::Object(object)) => {
                Ok(object.is_html_dda())
            }
            (JsValue::Object(_), _) => {
                let primitive =
                    self.to_primitive_with_hint(dom, left.clone(), PrimitiveHint::Default)?;
                self.loose_equal(dom, &primitive, right)
            }
            (_, JsValue::Object(_)) => {
                let primitive =
                    self.to_primitive_with_hint(dom, right.clone(), PrimitiveHint::Default)?;
                self.loose_equal(dom, left, &primitive)
            }
            _ => abstract_equal(left, right),
        }
    }

    /// The `in` operator: property existence on objects, index bounds on
    /// strings.
    pub(super) fn property_in(
        &mut self,
        dom: &mut Dom,
        key: &JsValue,
        container: &JsValue,
    ) -> Result<bool, JsError> {
        // ToPropertyKey runs only once the right-hand side is known to be an
        // object (ECMA-262 13.10.1), so a TypeError comes before any `toString`.
        let converted;
        let key = if matches!(container, JsValue::Object(_)) {
            converted = self.to_property_key_value(dom, key.clone())?;
            &converted
        } else {
            key
        };
        if let JsValue::Symbol(symbol) = key {
            return match container {
                JsValue::Object(object) => {
                    let key = PropertyName::Symbol(symbol.clone());
                    self.has_property_value(dom, *object, &key)
                }
                _ => Err(JsError::type_error(
                    "right-hand side of 'in' must be an object",
                )),
            };
        }
        let name = key.to_js_string();
        match container {
            JsValue::Object(object) => {
                self.ensure_deferred_namespace(dom, *object, Some(&name.to_lossy()))?;
                if matches!(self.realm.host_ref(*object), Some(ObjectHost::Proxy { .. })) {
                    return self.proxy_has(dom, *object, &(name).to_key());
                }
                // ECMA-262 10.4.5.2 [[HasProperty]]: a canonical numeric key of a
                // typed array is answered by its validity alone, never the chain.
                match self.realm.typed_key(*object, &name.to_key()) {
                    TypedKey::Element(_) => return Ok(true),
                    TypedKey::Invalid => return Ok(false),
                    TypedKey::Ordinary => {}
                }
                if self.realm.get_property(*object, &(name).to_key()).is_some() {
                    return Ok(true);
                }
                if let Some(ObjectHost::StringPrimitive(text)) = self.realm.host(*object) {
                    // A String exotic object's indexed properties are numbered
                    // in code units, so `2 in '\u{1F600}'` is false and
                    // `1 in '\u{1F600}'` is true.
                    if let Ok(index) = name.to_lossy().parse::<usize>() {
                        return Ok(index < text.len());
                    }
                    return Ok(name == "length");
                }
                // Not an own property: a proxy on the prototype chain answers.
                // Host objects (`window`, `document`, elements, styles, ...)
                // expose most of their surface through the runtime's dynamic
                // property path rather than own descriptors, so `in` and
                // `with (document)` still have to see those members. A member
                // whose value is `undefined` is indistinguishable from an
                // absent one on that path, which only affects optional slots.
                if self.has_property_value(dom, *object, &PropertyName::String((name).to_key()))? {
                    return Ok(true);
                }
                if self
                    .realm
                    .host_ref(*object)
                    .is_some_and(|host| !matches!(host, ObjectHost::Ordinary))
                {
                    let value = self.get_member(dom, *object, &(name).to_lossy())?;
                    return Ok(!matches!(value, JsValue::Undefined));
                }
                Ok(false)
            }
            _ => Err(JsError::type_error(
                "right-hand side of 'in' must be an object",
            )),
        }
    }

    pub(super) fn instanceof(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
        constructor: &JsValue,
    ) -> Result<bool, JsError> {
        // ECMA-262 13.10.2 InstanceofOperator: `GetMethod(C, @@hasInstance)`
        // wins when present; otherwise `C` must be callable and
        // `OrdinaryHasInstance` decides.
        let constructor = Self::require_object(constructor)?;
        let method =
            self.get_symbol_value(dom, constructor, &JsSymbol::well_known("@@hasInstance"))?;
        if !matches!(method, JsValue::Undefined | JsValue::Null) {
            let method = Self::require_callable_object(&method, &self.realm)?;
            let result = self.call_with_this(
                dom,
                method,
                std::slice::from_ref(value),
                JsValue::Object(constructor),
            )?;
            return Ok(result.is_truthy());
        }
        if !Self::is_callable_object(constructor, &self.realm) {
            return Err(JsError::type_error(format!(
                "right-hand side of instanceof is not callable: host={:?}",
                self.realm.host(constructor)
            )));
        }
        self.ordinary_has_instance(dom, &JsValue::Object(constructor), value)
    }

    pub(super) fn create_binding(
        &mut self,
        name: &str,
        kind: VariableKind,
        initialized: bool,
        value: JsValue,
    ) -> Result<(), JsError> {
        self.create_binding_owned(Rc::from(name), kind, initialized, value)
    }

    /// `create_binding` with a shared binding key: the call path and activation
    /// plans already hold one, so the map entry reuses it.
    pub(super) fn create_binding_owned(
        &mut self,
        key: types::BindingKey,
        kind: VariableKind,
        initialized: bool,
        value: JsValue,
    ) -> Result<(), JsError> {
        let name = &*key;
        let mutable = !kind.is_immutable();
        // A script's var environment is global even while a catch/block
        // lexical scope is active. Module and function environments mark a
        // distinct var scope. Do not declare a loop's var in its catch binding.
        if self.environment.is_empty()
            || (kind == VariableKind::Var
                && !self
                    .environment
                    .iter()
                    .rev()
                    .any(|scope| scope.borrow().function_scope))
        {
            match self.global_bindings().get(name) {
                Some(GlobalBinding::Var) if kind == VariableKind::Var => return Ok(()),
                Some(GlobalBinding::Lexical(_)) => {
                    return Err(JsError::syntax(
                        format!("global binding {name:?} is already declared"),
                        0,
                    ));
                }
                // A configurable object-record binding may now also be
                // shadowed by a declarative one; the property stays intact.
                _ => {}
            }
            // Global `var` declarations are allowed to coexist with an
            // existing Window property. The declaration itself must not
            // overwrite hosts such as the read-only `window.parent`.
            let global = self.realm.global_object();
            let existing_window_property =
                kind == VariableKind::Var && self.realm.own_property(global, name).is_some();
            let binding = if kind == VariableKind::Var {
                // CreateGlobalVarBinding(name, false) (ECMA-262 9.1.1.4.17): a
                // script's `var` is a non-configurable global property.
                if !existing_window_property
                    && !self.realm.define_property(
                        global,
                        name,
                        PropertyDescriptor {
                            empty_accessor: false,
                            value,
                            writable: true,
                            enumerable: true,
                            configurable: false,
                            getter: None,
                            setter: None,
                        },
                    )
                {
                    return Err(JsError::type_error(format!(
                        "global property {name:?} cannot be defined"
                    )));
                }
                GlobalBinding::Var
            } else {
                GlobalBinding::Lexical(Binding {
                    value,
                    mutable,
                    initialized,
                    kind,
                })
            };
            self.global_bindings_mut().insert(name.to_owned(), binding);
            return Ok(());
        }
        let target_index = if kind == VariableKind::Var {
            // The call environment is the innermost one for an ordinary call;
            // only a block scope or a `with`/catch record makes the search go
            // further out.
            let last = self.environment.len().saturating_sub(1);
            if self
                .environment
                .get(last)
                .is_some_and(|scope| scope.borrow().function_scope)
            {
                last
            } else {
                self.environment
                    .iter()
                    .rposition(|scope| scope.borrow().function_scope)
                    .unwrap_or(last)
            }
        } else {
            self.environment.len().saturating_sub(1)
        };
        let target = self
            .environment
            .get(target_index)
            .expect("non-empty environment chain has a declaration target");
        let is_document = name == "document";
        let mut target = target.borrow_mut();
        match target.bindings.entry(key) {
            Entry::Occupied(existing) => {
                if kind == VariableKind::Var && existing.get().kind == VariableKind::Var {
                    return Ok(());
                }
                return Err(JsError::syntax(
                    format!(
                        "binding {:?} is already declared in this scope",
                        existing.key()
                    ),
                    0,
                ));
            }
            Entry::Vacant(slot) => {
                slot.insert(Binding {
                    value,
                    mutable,
                    initialized,
                    kind,
                });
            }
        }
        if Self::binding_trace_enabled() && is_document {
            eprintln!(
                "[bind create document depth={} scopes={} initialized={initialized} | stack {:?}]",
                self.calls_active,
                self.environment.len(),
                self.debug_call_stack()
            );
        }
        Ok(())
    }

    pub(super) fn initialize_binding(
        &mut self,
        dom: &mut Dom,
        name: &str,
        value: JsValue,
        kind: VariableKind,
    ) -> Result<(), JsError> {
        // `var x = v` is a PutValue on the resolved reference (ECMA-262
        // 14.3.2.1), so inside a `with` body it writes the binding object.
        // The chain scan runs only when a `with` record is actually present.
        if kind == VariableKind::Var
            && self.environment_has_with_scope()
            && let Some(depth) = self.resolve_name(dom, name)?
            && let Some(object) = self.with_object_at(depth)
        {
            return self.set_with_binding(dom, object, name, value);
        }
        if kind.is_disposable() {
            // `InitializeBinding` with a non-normal hint adds the value to the
            // resources of its scope, before the binding is initialized.
            let scope = self
                .environment
                .last()
                .cloned()
                .ok_or_else(|| JsError::syntax("using declaration outside a block", 0))?;
            self.add_disposable_resource(dom, &scope, value.clone(), kind)?;
        }
        if kind == VariableKind::Var
            && self
                .realm
                .has_own_accessor(self.realm.global_object(), name)
            && self.resolve_name(dom, name)?.is_none()
        {
            return self.write_global_binding(dom, name, value);
        }
        self.initialize_declared_binding(name, value, kind)
    }

    /// Initialize the innermost binding of `name` without consulting `with`
    /// objects. Hoisted declarations use this: they are created before any
    /// `with` body inside their scope runs.
    pub(super) fn initialize_declared_binding(
        &mut self,
        name: &str,
        value: JsValue,
        kind: VariableKind,
    ) -> Result<(), JsError> {
        for scope in self.environment.iter().rev() {
            let mut scope = scope.borrow_mut();
            if let Some(binding) = scope.bindings.get_mut(name) {
                if binding.initialized && kind != VariableKind::Var {
                    return Err(JsError::syntax(
                        format!("binding {name:?} is already initialized"),
                        0,
                    ));
                }
                binding.value = value;
                binding.initialized = true;
                if Self::binding_trace_enabled() && name == "document" {
                    let assigned_object = matches!(binding.value, JsValue::Object(_));
                    eprintln!(
                        "[bind assign document depth={} scopes={} is_object={assigned_object}]",
                        self.calls_active,
                        self.environment.len()
                    );
                }
                return Ok(());
            }
        }
        if let Some(binding) = self.global_bindings_mut().get_mut(name) {
            if let GlobalBinding::Lexical(binding) = binding {
                if binding.initialized {
                    return Err(JsError::syntax(
                        format!("global binding {name:?} is already initialized"),
                        0,
                    ));
                }
                binding.value = value;
                binding.initialized = true;
                return Ok(());
            }
            if self.realm.set_global(name, value) {
                if kind == VariableKind::Var && name == "onload" {
                    self.window_load_idl_changed(self.current_realm())?;
                }
                return Ok(());
            }
            if kind == VariableKind::Var {
                // A sloppy global `var` initializer assignment to a
                // read-only Window property fails silently in browsers.
                return Ok(());
            }
            return Err(JsError::type_error(format!(
                "global property {name:?} is not writable"
            )));
        }
        // A sloppy `var` whose binding a `delete` removed while its initializer ran is
        // created again in the variable scope (ECMA-262 9.1.1.2.5 step 3).
        if let Some(depth) = self
            .variable_scope_depth()
            .filter(|_| kind == VariableKind::Var && !self.code_is_strict())
        {
            let mut record = self.environment[depth].borrow_mut();
            record.bindings.insert(
                Rc::from(name),
                Binding {
                    value,
                    mutable: true,
                    initialized: true,
                    kind: VariableKind::Var,
                },
            );
            record.deletable.insert(name.to_owned());
            return Ok(());
        }
        Err(JsError::reference(format!("{name} is not defined")))
    }

    /// Resolve `name` through the environment chain (ECMA-262 9.1.2.1
    /// `GetIdentifierReference`). The result is the index in `self.environment`
    /// of the innermost record that binds `name`, or `None` when only the
    /// global environment can bind it.
    pub(super) fn resolve_name(
        &mut self,
        dom: &mut Dom,
        name: &str,
    ) -> Result<Option<usize>, JsError> {
        let mut depth = self.environment.len();
        while depth > 0 {
            depth -= 1;
            let (declares, with_object) = {
                let scope = self.environment[depth].borrow();
                (
                    scope.bindings.contains_key(name) || scope.imports.contains_key(name),
                    scope.with_object,
                )
            };
            if declares {
                return Ok(Some(depth));
            }
            if let Some(object) = with_object
                && self.with_object_has_binding(dom, object, name)?
            {
                return Ok(Some(depth));
            }
        }
        Ok(None)
    }

    /// The binding object of the `with` record at `depth`, if it is one.
    fn with_object_at(&self, depth: usize) -> Option<ObjectId> {
        self.environment
            .get(depth)
            .and_then(|scope| scope.borrow().with_object)
    }

    /// Whether any record of the current chain is a `with` object environment.
    /// A captured chain can contain one after its `with` body has finished, so
    /// this inspects the records instead of counting active statements.
    fn environment_has_with_scope(&self) -> bool {
        self.environment
            .iter()
            .any(|scope| scope.borrow().with_object.is_some())
    }

    /// `HasBinding` of an object environment record with `withEnvironment`
    /// (ECMA-262 9.1.1.2.1): the property exists and `@@unscopables` does not
    /// block it.
    fn with_object_has_binding(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        name: &str,
    ) -> Result<bool, JsError> {
        // Compiler-created coroutine temporaries are not JavaScript
        // IdentifierNames. A with-object (even a Proxy) must never observe
        // or shadow them through HasBinding.
        if name.starts_with('%') {
            return Ok(false);
        }
        if !self.property_in(
            dom,
            &JsValue::String((name.to_owned()).into()),
            &JsValue::Object(object),
        )? {
            return Ok(false);
        }
        let unscopables =
            self.get_symbol_value(dom, object, &JsSymbol::well_known("@@unscopables"))?;
        if let JsValue::Object(unscopables) = unscopables {
            return Ok(!self.get_member(dom, unscopables, name)?.is_truthy());
        }
        Ok(true)
    }

    /// `SetMutableBinding` of an object environment record (ECMA-262 9.1.1.2.5).
    /// Sloppy code never throws for a property that has since gone, but the
    /// existence check is still performed, as the specification does.
    fn set_with_binding(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        name: &str,
        value: JsValue,
    ) -> Result<(), JsError> {
        let still_exists = self.property_in(
            dom,
            &JsValue::String((name.to_owned()).into()),
            &JsValue::Object(object),
        )?;
        if !still_exists && self.code_is_strict() {
            return Err(JsError::reference(format!("{name} is not defined")));
        }
        self.set_member(dom, object, name, value)
    }

    /// `GetValue` of an identifier reference resolved by [`Self::resolve_name`];
    /// `None` reads the global environment.
    pub(super) fn read_resolved_binding(
        &mut self,
        dom: &mut Dom,
        scope: Option<usize>,
        name: &str,
    ) -> Result<JsValue, JsError> {
        let Some(depth) = scope else {
            return self.read_global_binding(dom, name);
        };
        if let Some(object) = self.with_object_at(depth) {
            // GetBindingValue of an object environment record (ECMA-262
            // 9.1.1.2.6): a property that has gone reads as undefined in
            // sloppy code and throws a ReferenceError in strict code.
            if !self.property_in(
                dom,
                &JsValue::String((name.to_owned()).into()),
                &JsValue::Object(object),
            )? {
                return if self.code_is_strict() {
                    Err(JsError::reference(format!("{name} is not defined")))
                } else {
                    Ok(JsValue::Undefined)
                };
            }
            return self.get_member(dom, object, name);
        }
        let environment = self.environment[depth].borrow();
        if let Some(binding) = environment.bindings.get(name) {
            if !binding.initialized {
                return Err(JsError::reference(format!(
                    "cannot access {name} before initialization"
                )));
            }
            return Ok(binding.value.clone());
        }
        let import = environment.imports.get(name).cloned();
        drop(environment);
        match import {
            Some(import) => self.read_import(&import),
            None => unreachable!("resolution found a binding or import in this record"),
        }
    }

    fn read_global_binding(&mut self, dom: &mut Dom, name: &str) -> Result<JsValue, JsError> {
        match self.global_bindings().get(name) {
            Some(GlobalBinding::Lexical(binding)) => {
                if !binding.initialized {
                    return Err(JsError::reference(format!(
                        "cannot access {name} before initialization"
                    )));
                }
                return Ok(binding.value.clone());
            }
            Some(GlobalBinding::Var) => {
                // A `var` lives as an ordinary data property of the global
                // object. Retain the data-property fast path for global reads.
                if let Some(value) = self.realm.own_data_value(self.realm.global_object(), name) {
                    return Ok(value);
                }
            }
            None => {}
        }
        if name == "devicePixelRatio" {
            return Ok(JsValue::Number(self.device_pixel_ratio));
        }
        if let Some(value) = match name {
            "innerWidth" | "outerWidth" => Some(self.viewport.width),
            "innerHeight" | "outerHeight" => Some(self.viewport.height),
            "scrollX" | "pageXOffset" => Some(self.viewport.x),
            "scrollY" | "pageYOffset" => Some(self.viewport.y),
            _ => None,
        } {
            return Ok(JsValue::Number(f64::from(value)));
        }
        let global = self.realm.global_object();
        if self.realm.has_own_accessor(global, name) {
            return self.get_member(dom, global, name);
        }
        if let Some(value) = self.realm.global(name) {
            return Ok(value);
        }
        self.named_access_value(dom, global, name)?
            .ok_or_else(|| JsError::reference(format!("{name} is not defined")))
    }

    /// Whether the running code is strict mode code: the innermost active frame's
    /// own strictness, or the top-level script's when no frame is active.
    pub(super) fn code_is_strict(&self) -> bool {
        self.class_frames
            .last()
            .map_or(self.root_strict, |frame| frame.strict)
    }

    /// `GetValue` of an identifier reference: walk the environment chain
    /// innermost first and read the binding in the same pass. This is the hot
    /// path for every identifier read, so it does not resolve a depth and then
    /// look the same name up again.
    pub(super) fn lookup_binding(&mut self, dom: &mut Dom, name: &str) -> Result<JsValue, JsError> {
        let mut depth = self.environment.len();
        while depth > 0 {
            depth -= 1;
            let with_object;
            {
                let scope = self.environment[depth].borrow();
                if let Some(binding) = scope.bindings.get(name) {
                    if !binding.initialized {
                        return Err(JsError::reference(format!(
                            "cannot access {name} before initialization"
                        )));
                    }
                    return Ok(binding.value.clone());
                }
                if let Some(import) = scope.imports.get(name) {
                    let import = import.clone();
                    drop(scope);
                    return self.read_import(&import);
                }
                with_object = scope.with_object;
            }
            if let Some(object) = with_object
                && self.with_object_has_binding(dom, object, name)?
            {
                return self.read_resolved_binding(dom, Some(depth), name);
            }
        }
        self.read_global_binding(dom, name)
    }

    /// `GetValue` of an identifier together with the index of the record that
    /// bound it, in one scope-chain pass. A call target needs the record to get
    /// a `with` object's receiver, and must not walk the chain a second time.
    pub(super) fn lookup_binding_reference(
        &mut self,
        dom: &mut Dom,
        name: &str,
    ) -> Result<(JsValue, Option<usize>), JsError> {
        let mut depth = self.environment.len();
        while depth > 0 {
            depth -= 1;
            let with_object;
            {
                let scope = self.environment[depth].borrow();
                if let Some(binding) = scope.bindings.get(name) {
                    if !binding.initialized {
                        return Err(JsError::reference(format!(
                            "cannot access {name} before initialization"
                        )));
                    }
                    return Ok((binding.value.clone(), Some(depth)));
                }
                if let Some(import) = scope.imports.get(name) {
                    let import = import.clone();
                    drop(scope);
                    return Ok((self.read_import(&import)?, Some(depth)));
                }
                with_object = scope.with_object;
            }
            if let Some(object) = with_object
                && self.with_object_has_binding(dom, object, name)?
            {
                let value = self.read_resolved_binding(dom, Some(depth), name)?;
                return Ok((value, Some(depth)));
            }
        }
        let value = self.read_global_binding(dom, name)?;
        Ok((value, None))
    }

    /// In-place `s += rhs` / `s = s + rhs` for a local mutable string binding.
    /// The old buffer is taken out of the binding so the append can reuse its
    /// capacity when no other value shares it; the result is stored back and
    /// returned. When the fast path does not apply, returns the operands
    /// unchanged for the generic operation and write.
    fn try_append_local_string(
        &mut self,
        depth: usize,
        name: &str,
        current: JsValue,
        right: JsValue,
    ) -> Result<JsValue, (JsValue, JsValue)> {
        if matches!(right, JsValue::Object(_) | JsValue::Symbol(_)) {
            return Err((current, right));
        }
        let JsValue::String(current_string) = current else {
            return Err((current, right));
        };
        let right_string = match right {
            JsValue::String(text) => text,
            other => other.to_js_string(),
        };
        let fallback = |current_string: JsString, right_string: JsString| {
            (
                JsValue::String(current_string),
                JsValue::String(right_string),
            )
        };
        let Some(environment) = self.environment.get(depth) else {
            return Err(fallback(current_string, right_string));
        };
        if environment.borrow().with_object.is_some() {
            return Err(fallback(current_string, right_string));
        }
        let Ok(mut scope) = environment.try_borrow_mut() else {
            return Err(fallback(current_string, right_string));
        };
        let Some(binding) = scope.bindings.get_mut(name) else {
            return Err(fallback(current_string, right_string));
        };
        if !binding.mutable || !binding.initialized {
            return Err(fallback(current_string, right_string));
        }
        let JsValue::String(bound) = &binding.value else {
            return Err(fallback(current_string, right_string));
        };
        if !bound.shares_buffer(&current_string) {
            return Err(fallback(current_string, right_string));
        }
        binding.value = JsValue::Undefined;
        let combined = current_string.concat_owned(&right_string);
        let result = JsValue::String(combined.clone());
        binding.value = JsValue::String(combined);
        Ok(result)
    }

    /// `PutValue` of an identifier reference resolved by [`Self::resolve_name`];
    /// `None` writes the global environment.
    pub(super) fn write_resolved_binding(
        &mut self,
        dom: &mut Dom,
        scope: Option<usize>,
        name: &str,
        value: JsValue,
    ) -> Result<(), JsError> {
        let Some(depth) = scope else {
            return self.write_global_binding(dom, name, value);
        };
        if let Some(object) = self.with_object_at(depth) {
            return self.set_with_binding(dom, object, name, value);
        }
        let strict = self.code_is_strict();
        let mut environment = self.environment[depth].borrow_mut();
        if let Some(binding) = environment.bindings.get_mut(name) {
            if !binding.initialized {
                return Err(JsError::reference(format!(
                    "cannot access {name} before initialization"
                )));
            }
            if !binding.mutable {
                // An immutable binding made with `strict = false` ignores the write
                // in sloppy code (CreateImmutableBinding, ECMA-262 9.1.1.1.2).
                if binding.kind == VariableKind::FunctionName && !strict {
                    return Ok(());
                }
                return Err(JsError::type_error(format!(
                    "assignment to constant binding {name:?}"
                )));
            }
            binding.value = value;
            return Ok(());
        }
        // Only an import binding is left, and imports are immutable.
        Err(JsError::type_error(format!(
            "assignment to constant binding {name:?}"
        )))
    }

    fn write_global_binding(
        &mut self,
        dom: &mut Dom,
        name: &str,
        value: JsValue,
    ) -> Result<(), JsError> {
        if let Some(GlobalBinding::Lexical(binding)) = self.global_bindings_mut().get_mut(name) {
            if !binding.initialized {
                return Err(JsError::reference(format!(
                    "cannot access {name} before initialization"
                )));
            }
            if !binding.mutable {
                return Err(JsError::type_error(format!(
                    "assignment to constant binding {name:?}"
                )));
            }
            binding.value = value;
            return Ok(());
        }
        // An unresolvable reference in strict code throws (PutValue, ECMA-262
        // 6.2.5.6); sloppy code creates the global. A named property of the
        // window resolves the reference (HasProperty of the global object).
        if self.code_is_strict()
            && self.realm.global(name).is_none()
            && !self.named_global_exists(dom, name)?
        {
            return Err(JsError::reference(format!("{name} is not defined")));
        }
        // Accessor bindings use their real [[Set]], including strict code.
        if self
            .realm
            .has_own_accessor(self.realm.global_object(), name)
        {
            return self.set_value(dom, self.realm.global_object(), name, value);
        }
        // A failed [[Set]] throws only in strict code (PutValue, ECMA-262 6.2.5.6).
        let set = self.realm.set_global(name, value);
        if set && name == "onload" {
            self.window_load_idl_changed(self.current_realm())?;
        }
        if set || !self.code_is_strict() {
            Ok(())
        } else {
            Err(JsError::type_error(format!(
                "global property {name:?} is not writable"
            )))
        }
    }

    pub(super) fn assign_binding(
        &mut self,
        dom: &mut Dom,
        name: &str,
        value: JsValue,
    ) -> Result<(), JsError> {
        // Resolve and write in one pass, like `lookup_binding`: the common
        // local/`var` assignment must not walk the chain twice.
        let strict = self.code_is_strict();
        let mut depth = self.environment.len();
        while depth > 0 {
            depth -= 1;
            {
                let mut environment = self.environment[depth].borrow_mut();
                if let Some(binding) = environment.bindings.get_mut(name) {
                    if !binding.initialized {
                        return Err(JsError::reference(format!(
                            "cannot access {name} before initialization"
                        )));
                    }
                    if !binding.mutable {
                        // An immutable binding made with `strict = false` ignores the write
                        // in sloppy code (CreateImmutableBinding, ECMA-262 9.1.1.1.2).
                        if binding.kind == VariableKind::FunctionName && !strict {
                            return Ok(());
                        }
                        return Err(JsError::type_error(format!(
                            "assignment to constant binding {name:?}"
                        )));
                    }
                    binding.value = value;
                    return Ok(());
                }
                // Only an import binding is left in a record that resolves the
                // name; imports are immutable.
                if environment.imports.contains_key(name) {
                    return Err(JsError::type_error(format!(
                        "assignment to constant binding {name:?}"
                    )));
                }
                let with_object = environment.with_object;
                drop(environment);
                if let Some(object) = with_object
                    && self.with_object_has_binding(dom, object, name)?
                {
                    return self.set_with_binding(dom, object, name, value);
                }
            }
        }
        self.write_global_binding(dom, name, value)
    }

    /// Whether `name` is bound in the global environment (its global
    /// bindings or the global object).
    fn global_name_exists(&mut self, dom: &mut Dom, name: &str) -> Result<bool, JsError> {
        if self.global_bindings().contains_key(name) || self.realm.global(name).is_some() {
            return Ok(true);
        }
        self.named_global_exists(dom, name)
    }

    /// Whether the window of the current realm names `name` with a named
    /// property (HTML §7.4.4): the global object's named properties object holds it.
    fn named_global_exists(&mut self, dom: &mut Dom, name: &str) -> Result<bool, JsError> {
        let global = self.realm.global_object();
        Ok(self.named_access_value(dom, global, name)?.is_some())
    }

    /// `with (object) body` (ECMA-262 14.11.2): the body runs in an object
    /// environment record over `ToObject(object)`.
    pub(super) fn evaluate_with_statement(
        &mut self,
        dom: &mut Dom,
        object: &Expr,
        body: &Statement,
    ) -> Result<Completion, JsError> {
        let value = self.evaluate(dom, object)?;
        let object = self.to_object(&value)?;
        self.environment
            .push(Rc::new(RefCell::new(EnvironmentRecord {
                with_object: Some(object),
                ..EnvironmentRecord::default()
            })));
        let result = self.evaluate_statement(dom, body);
        self.environment.pop();
        result.map(|completion| update_empty(completion, &JsValue::Undefined))
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn get_member(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        property: &str,
    ) -> Result<JsValue, JsError> {
        self.consume_step()?;
        if property == "prototype" {
            self.ensure_inherited_function_prototype(object)?;
        }
        // Plain object properties are by far the common read. An own data
        // property in the object's property map answers before every exotic
        // check (a String wrapper's characters, a typed array's elements and a
        // namespace's exports are not stored in that map, so they fall through).
        if !matches!(
            self.realm.host_ref(object),
            Some(ObjectHost::Proxy { .. } | ObjectHost::ModuleNamespace(_))
        ) && let Some(value) = self.realm.own_data_value(object, property)
        {
            return Ok(value);
        }
        // Import-defer namespaces are rare; skip the realm and namespace
        // lookups entirely on pages that have none. This is the common
        // property-read path for every bundle.
        if self.realm.has_deferred_namespace() {
            self.ensure_deferred_namespace(dom, object, Some(property))?;
            if self.realm.own_property(object, property).is_none() {
                self.ensure_deferred_read(dom, self.realm.get_prototype(object), property)?;
            }
        }
        // A namespace export reads its binding, which throws while the binding is uninitialized (ECMA-262 10.4.6.8).
        if let Some(local) = self.realm.uninitialized_namespace_binding(object, property) {
            return Err(JsError::reference(format!(
                "cannot access {local} before initialization"
            )));
        }
        if matches!(self.realm.host_ref(object), Some(ObjectHost::Proxy { .. })) {
            return self.proxy_get(dom, object, property);
        }
        // ECMA-262 10.4.5.4 [[Get]]: a canonical numeric key of a typed array is
        // an element read, and one that is not a valid index reads as undefined
        // without consulting the prototype chain.
        match self.realm.typed_key(object, property) {
            TypedKey::Element(index) => return Ok(self.realm.typed_element_at(object, index)),
            TypedKey::Invalid => return Ok(JsValue::Undefined),
            TypedKey::Ordinary => {}
        }
        // Own data properties win outright (instance fields such as a
        // RegExp's `source`); own accessors run their getter.
        if let Some(descriptor) = self.realm.own_property(object, property) {
            if descriptor.is_accessor() {
                return self.get_value(dom, object, property);
            }
            return Ok(descriptor.value);
        }
        // A form's controls, by index and by name, answer before its prototype
        // chain: an `HTMLFormElement` is `[LegacyOverrideBuiltIns]` (HTML §4.10.3).
        // An own property has already answered above.
        if matches!(
            self.realm.host_ref(object),
            Some(ObjectHost::Node(node)) if dom.is_form_element(*node)
        ) && let Some(member) = self.exotic_member(dom, object, property)?
        {
            return Ok(member.value);
        }
        // A proxy on the prototype chain answers before any later holder.
        if self.realm.has_proxy_objects()
            && let Some(value) = self.proxy_inherited_get(dom, object, property)?
        {
            return Ok(value);
        }
        let inherited = self
            .realm
            .get_property_descriptor_with_origin(object, property);
        // Ordinary objects, arrays, and String exotic objects have no
        // synthesized methods to compete with the genuine prototype chain.
        // String's own indexed characters/length have already answered.
        // Proxy prototypes, deferred namespace evaluation and own accessors
        // have been handled above. Keep named-window access for a miss:
        // Object.create(window) can inherit the WindowProperties object.
        if object != self.realm.global_object()
            && matches!(
                self.realm.host_ref(object),
                Some(ObjectHost::Ordinary | ObjectHost::Array | ObjectHost::StringPrimitive(_))
            )
        {
            if let Some((descriptor, _)) = inherited {
                if descriptor.is_accessor() {
                    return self.get_value(dom, object, property);
                }
                return Ok(descriptor.value);
            }
            if let Some(value) = self.named_access_value(dom, object, property)? {
                return Ok(value);
            }
            return self.get_value(dom, object, property);
        }
        // Collection methods and iterator methods live on their prototypes.
        // Avoid copying the full entry vector and lookup index on every read.
        // Own properties and proxy prototypes have already answered above.
        if matches!(
            self.realm.host_ref(object),
            Some(ObjectHost::Collection { .. } | ObjectHost::CollectionIterator { .. })
        ) && let Some((descriptor, holder)) = &inherited
            && *holder != self.realm.object_prototype_id()
        {
            if descriptor.is_accessor() {
                return self.get_value(dom, object, property);
            }
            return Ok(descriptor.value.clone());
        }
        if object == self.realm.global_object() {
            let value = match property {
                "innerWidth" | "outerWidth" => Some(f64::from(self.viewport.width)),
                "innerHeight" | "outerHeight" => Some(f64::from(self.viewport.height)),
                "scrollX" | "pageXOffset" => Some(f64::from(self.viewport.x)),
                "scrollY" | "pageYOffset" => Some(f64::from(self.viewport.y)),
                "devicePixelRatio" => Some(self.device_pixel_ratio),
                _ => None,
            };
            if let Some(value) = value {
                return Ok(JsValue::Number(value));
            }
        }
        // A live collection or static NodeList answers `length` and its indexed
        // members from its own members, before any prototype member.
        if matches!(
            self.realm.host_ref(object),
            Some(ObjectHost::LiveCollection { .. } | ObjectHost::StaticNodeList(_))
        ) && let Some(value) = self.collection_property(dom, object, property)?
        {
            return Ok(value);
        }
        // Node identity properties apply to every node wrapper, including
        // the Document host.
        if matches!(
            self.realm.host_ref(object),
            Some(ObjectHost::Document(_) | ObjectHost::Node(_))
        ) {
            let Some(ObjectHost::Document(node_id) | ObjectHost::Node(node_id)) =
                self.realm.host(object)
            else {
                unreachable!("checked above")
            };
            match property {
                "nodeType" => {
                    return Ok(JsValue::Number(
                        match dom.node(node_id).map(render_dom::Node::kind) {
                            Some(NodeKind::Element(_)) => 1.0,
                            Some(NodeKind::Text(_)) => 3.0,
                            Some(NodeKind::Comment(_)) => 8.0,
                            Some(NodeKind::Document) => 9.0,
                            Some(NodeKind::DocumentType(_)) => 10.0,
                            Some(NodeKind::DocumentFragment | NodeKind::ShadowRoot(_)) => 11.0,
                            Some(NodeKind::ProcessingInstruction { .. }) => 7.0,
                            _ => 0.0,
                        },
                    ));
                }
                "nodeName" | "tagName" => {
                    let name = match dom.node(node_id).map(render_dom::Node::kind) {
                        // The qualified name is upper-cased only for HTML
                        // elements in an HTML document (DOM §4.9.1).
                        Some(NodeKind::Element(element)) => {
                            let qualified = element.qualified_name();
                            if element.namespace == render_dom::Namespace::Html {
                                qualified.to_ascii_uppercase()
                            } else {
                                qualified
                            }
                        }
                        Some(NodeKind::DocumentType(doctype)) => doctype.name.clone(),
                        Some(NodeKind::ProcessingInstruction { target, .. }) => target.clone(),
                        Some(other) => other.name().to_owned(),
                        None => String::new(),
                    };
                    return Ok(JsValue::String((name).into()));
                }
                "namespaceURI" | "localName" | "prefix" => {
                    if let Some(NodeKind::Element(element)) =
                        dom.node(node_id).map(render_dom::Node::kind)
                    {
                        let value = match property {
                            "namespaceURI" => {
                                element.namespace.uri().map_or(JsValue::Null, |uri| {
                                    JsValue::String((uri.to_owned()).into())
                                })
                            }
                            "localName" => JsValue::String((element.local_name.clone()).into()),
                            _ => element
                                .prefix
                                .clone()
                                .map_or(JsValue::Null, |prefix| JsValue::String((prefix).into())),
                        };
                        return Ok(value);
                    }
                }
                // DOM §4.4: use the node document, which can change on adoption.
                "baseURI" => {
                    let base = self
                        .reflection_base_for(dom, node_id)
                        .map_or_else(|| self.document_url_string(), |url| url.to_string());
                    return Ok(JsValue::String(base.into()));
                }
                "target" => {
                    if let Some(NodeKind::ProcessingInstruction { target, .. }) =
                        dom.node(node_id).map(render_dom::Node::kind)
                    {
                        return Ok(JsValue::String((target.clone()).into()));
                    }
                }
                "name" | "publicId" | "systemId" => {
                    if let Some(NodeKind::DocumentType(doctype)) =
                        dom.node(node_id).map(render_dom::Node::kind)
                    {
                        let value = match property {
                            "name" => doctype.name.clone(),
                            "publicId" => doctype.public_id.clone(),
                            _ => doctype.system_id.clone(),
                        };
                        return Ok(JsValue::String((value).into()));
                    }
                }
                "length" => {
                    if let Some(length) =
                        crate::runtime::builtins::dom_character_data::character_data_length(
                            dom, node_id,
                        )
                    {
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "text lengths stay far below any precision boundary"
                        )]
                        return Ok(JsValue::Number(length as f64));
                    }
                }
                "textContent"
                    if matches!(
                        dom.node(node_id).map(render_dom::Node::kind),
                        Some(NodeKind::Document | NodeKind::DocumentType(_))
                    ) =>
                {
                    return Ok(JsValue::Null);
                }
                "nodeValue" | "data" => {
                    if let Some(data) =
                        crate::runtime::builtins::dom_character_data::character_data(dom, node_id)
                    {
                        return Ok(JsValue::String((data.to_owned()).into()));
                    }
                    // `nodeValue` is null for every node that holds no data;
                    // `data` is not a member of those nodes at all.
                    if property == "nodeValue" {
                        return Ok(JsValue::Null);
                    }
                }
                _ => {}
            }
        }
        // Reflected IDL attributes (reflect.rs) and the URL components of `a` and
        // `area` (hyperlink.rs) are read before any host-specific property, none
        // of which names one.
        if let Some(ObjectHost::Node(node)) = self.realm.host(object) {
            if let Some(rule) = Self::reflected_attribute(dom, node, property) {
                return self.read_reflected(dom, node, rule);
            }
            if is_hyperlink_component(dom, node, property) {
                return self.read_hyperlink_component(dom, node, property);
            }
        }
        // A document made by script answers its own URL, state and window.
        if let Some(ObjectHost::Document(document)) = self.realm.host(object)
            && let Some(value) = self.created_document_property(dom, document, property)
        {
            return Ok(value);
        }
        match self.realm.host(object) {
            Some(ObjectHost::Document(document)) => match property {
                // DOM §4.4: the document element is the first element child.
                "documentElement" => {
                    let element = dom
                        .children(document)
                        .unwrap_or_default()
                        .iter()
                        .copied()
                        .find(|child| is_element_node(dom, *child));
                    return match element {
                        Some(node) => self.wrap_node(dom, node),
                        None => Ok(JsValue::Null),
                    };
                }
                "body" | "head" => {
                    let tag = if property == "body" { "body" } else { "head" };
                    return match self.find_element_by_tag(dom, document, tag)? {
                        Some(node) => self.wrap_node(dom, node),
                        None => Ok(JsValue::Null),
                    };
                }
                // CSSOM §6.1: one live `StyleSheetList` per document.
                "styleSheets" => {
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(
                        self.realm.document_style_sheets_wrapper(document),
                    ));
                }
                "parentNode" | "parentElement" | "nextSibling" | "previousSibling"
                | "ownerDocument" => return Ok(JsValue::Null),
                "firstChild" | "lastChild" => {
                    let child = dom.children(document).and_then(|children| {
                        if property == "firstChild" {
                            children.first()
                        } else {
                            children.last()
                        }
                        .copied()
                    });
                    return match child {
                        Some(child) => self.wrap_node(dom, child),
                        None => Ok(JsValue::Null),
                    };
                }
                "childNodes" | "children" => {
                    self.ensure_heap_capacity(1)?;
                    let elements_only = property == "children";
                    return Ok(JsValue::Object(
                        self.realm.child_collection_wrapper(document, elements_only),
                    ));
                }
                "title" => {
                    let title = self.document_title(dom, document)?;
                    return Ok(JsValue::String(title.into()));
                }
                property if is_document_colour(property) => {
                    return self.read_document_colour(dom, document, property);
                }
                "readyState" => {
                    return Ok(JsValue::String(
                        (self.ready_state.as_str().to_owned()).into(),
                    ));
                }
                "compatMode" => {
                    return Ok(JsValue::String("CSS1Compat".into()));
                }
                "scrollingElement" => {
                    let root = match self.find_element_by_tag(dom, document, "html")? {
                        Some(node) => Some(node),
                        None => self.find_element_by_tag(dom, document, "body")?,
                    };
                    return match root {
                        Some(node) => self.wrap_node(dom, node),
                        None => Ok(JsValue::Null),
                    };
                }
                "cookie" => {
                    return Ok(JsValue::String((self.js_cookie_jar_serialize()).into()));
                }
                // The embedding window is the realm's global object.
                "defaultView" | "parentWindow" => {
                    return Ok(JsValue::Object(self.realm.global_object()));
                }
                // HTML §6.6.2: the focused area's element, or `body` when the
                // viewport is the focused area.
                "activeElement" => {
                    // DOM §4.2.2 DocumentOrShadowRoot: the focused element as seen
                    // from the document, so a focused element in a shadow tree
                    // reads as its outermost host.
                    if let Some(node) = dom.focused_element() {
                        let node = dom.retarget(node, Some(document));
                        return self.wrap_node(dom, node);
                    }
                    return match self.find_element_by_tag(dom, document, "body")? {
                        Some(node) => self.wrap_node(dom, node),
                        None => Ok(JsValue::Null),
                    };
                }
                // A document is its own shadow-including root (DOM §4.4).
                "isConnected" => return Ok(JsValue::Boolean(true)),
                _ => {}
            },
            Some(ObjectHost::Blob {
                bytes,
                content_type,
            }) => match property {
                "size" => {
                    return Ok(JsValue::Number(bytes.len() as f64));
                }
                "type" => return Ok(JsValue::String((content_type.clone()).into())),
                _ => {}
            },
            Some(ObjectHost::Node(node)) => match property {
                // HTML §4.12.1: `HTMLScriptElement.text` is the script's child
                // text. Deferred-script loaders (Bing's RMS among them) create
                // an element and assign `.text` instead of appending a text node.
                "text" if Self::is_script_element(dom, node) => {
                    return self
                        .text_content(dom, node)
                        .map(|text| JsValue::String(JsString::from(text)));
                }
                // CSSOM §6.4.1: the sheet a `<style>` or `<link
                // rel=stylesheet>` element owns, and `undefined` elsewhere.
                // Returning the object here is what makes
                // `document.styleSheets[i] === style.sheet` observable.
                "sheet" => {
                    if Self::is_style_sheet_owner(dom, node) {
                        self.ensure_heap_capacity(1)?;
                        return Ok(JsValue::Object(self.realm.style_sheet_wrapper(node)));
                    }
                    return Ok(JsValue::Undefined);
                }
                "textContent" => {
                    return self
                        .text_content(dom, node)
                        .map(|text| JsValue::String(JsString::from(text)));
                }
                // HTML §4.12.3: `HTMLTemplateElement.content` is the detached
                // DocumentFragment the parser fills instead of the element.
                "content"
                    if matches!(
                        dom.node(node).map(render_dom::Node::kind),
                        Some(render_dom::NodeKind::Element(element))
                            if element.namespace == render_dom::Namespace::Html
                                && element.local_name == "template"
                    ) =>
                {
                    return match dom.template_contents(node) {
                        Some(contents) => self.wrap_node(dom, contents),
                        None => Ok(JsValue::Null),
                    };
                }
                "clientWidth" | "offsetWidth" | "scrollWidth" | "clientHeight" | "offsetHeight"
                | "scrollHeight" | "clientLeft" | "clientTop" => {
                    self.ensure_element_geometry(dom);
                    let metrics = self.element_metrics.get(&node.as_u64());
                    let border = self
                        .element_geometry
                        .get(&node.as_u64())
                        .copied()
                        .unwrap_or_default();
                    let value = match property {
                        "clientWidth" => metrics.map_or(border.width, |m| m.client_width),
                        "scrollWidth" => metrics.map_or(border.width, |m| m.scroll_width),
                        "clientLeft" => metrics.map_or(0.0, |m| m.client_left),
                        "clientTop" => metrics.map_or(0.0, |m| m.client_top),
                        "offsetWidth" => border.width,
                        "clientHeight" => metrics.map_or(border.height, |m| m.client_height),
                        "scrollHeight" => metrics.map_or(border.height, |m| m.scroll_height),
                        _ => border.height,
                    };
                    return Ok(JsValue::Number(f64::from(value.round())));
                }
                "attributes" => {
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(self.realm.named_node_map_wrapper(node)));
                }
                "classList" => {
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(self.realm.class_list_wrapper(node)));
                }
                "dataset" => {
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(self.realm.dataset_wrapper(node)));
                }
                "style" => {
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(self.realm.style_declaration_wrapper(node)));
                }
                "isConnected" => {
                    // DOM connectedness includes documents that have no window.
                    let root = dom.shadow_including_root(node);
                    return Ok(JsValue::Boolean(matches!(
                        dom.node(root).map(render_dom::Node::kind),
                        Some(NodeKind::Document)
                    )));
                }
                // `shadowRoot` exists on elements only, and is null unless the
                // root is open (DOM §4.2.2).
                "shadowRoot" if is_element_node(dom, node) => {
                    let open = dom.shadow_root(node).filter(|root| {
                        dom.shadow_root_data(*root)
                            .is_some_and(|data| data.mode == render_dom::ShadowRootMode::Open)
                    });
                    return match open {
                        Some(root) => self.wrap_node(dom, root),
                        None => Ok(JsValue::Null),
                    };
                }
                // `assignedSlot` is a Slottable member, so elements and text (DOM §4.2.2.2).
                "assignedSlot" if is_element_node(dom, node) || is_text_node(dom, node) => {
                    return match dom.assigned_slot(node) {
                        Some(slot) => self.wrap_node(dom, slot),
                        None => Ok(JsValue::Null),
                    };
                }
                "host" if dom.shadow_root_data(node).is_some() => {
                    let host = dom.shadow_host(node).expect("checked by the guard");
                    return self.wrap_node(dom, host);
                }
                "mode" if dom.shadow_root_data(node).is_some() => {
                    let mode = dom
                        .shadow_root_data(node)
                        .map_or("", |data| data.mode.as_str());
                    return Ok(JsValue::String(mode.into()));
                }
                "delegatesFocus" if dom.shadow_root_data(node).is_some() => {
                    let delegates = dom
                        .shadow_root_data(node)
                        .is_some_and(|data| data.delegates_focus);
                    return Ok(JsValue::Boolean(delegates));
                }
                "slotAssignment" if dom.shadow_root_data(node).is_some() => {
                    let mode = dom
                        .shadow_root_data(node)
                        .map_or("", |data| data.slot_assignment.as_str());
                    return Ok(JsValue::String(mode.into()));
                }
                // DOM §4.2.2 DocumentOrShadowRoot: the focused element as seen from
                // this root, or null when it is outside the root's tree.
                "activeElement" if dom.shadow_root_data(node).is_some() => {
                    let focused = dom
                        .focused_element()
                        .map(|focused| dom.retarget(focused, Some(node)));
                    return match focused {
                        Some(candidate) if dom.root_node(candidate, false) == node => {
                            self.wrap_node(dom, candidate)
                        }
                        _ => Ok(JsValue::Null),
                    };
                }
                "innerHTML" | "outerHTML" => {
                    let html = if property == "innerHTML" {
                        serialize_html_fragment(dom, node)
                    } else {
                        serialize_html_node(dom, node)
                    };
                    return Ok(JsValue::String((html).into()));
                }
                "className" => {
                    return Ok(JsValue::String(
                        (dom.attribute(node, "class")?.unwrap_or_default().to_owned()).into(),
                    ));
                }
                "parentNode" | "parentElement" => {
                    let parent = dom.parent(node).filter(|parent| {
                        property == "parentNode"
                            || matches!(
                                dom.node(*parent).map(render_dom::Node::kind),
                                Some(NodeKind::Element(_))
                            )
                    });
                    return match parent {
                        Some(parent) => self.wrap_node(dom, parent),
                        None => Ok(JsValue::Null),
                    };
                }
                "firstChild" | "lastChild" | "nextSibling" | "previousSibling" => {
                    let related = match property {
                        "firstChild" => dom
                            .children(node)
                            .and_then(|children| children.first())
                            .copied(),
                        "lastChild" => dom
                            .children(node)
                            .and_then(|children| children.last())
                            .copied(),
                        "nextSibling" => dom.next_sibling(node),
                        _ => dom.previous_sibling(node),
                    };
                    return match related {
                        Some(related) => self.wrap_node(dom, related),
                        None => Ok(JsValue::Null),
                    };
                }
                "contentWindow" | "contentDocument"
                    if super::nested::is_html_element(dom, node, "iframe") =>
                {
                    return Ok(self.frame_content(dom, node, property == "contentDocument"));
                }
                "ownerDocument" => {
                    // DOM §4.4: the node document, which is the document the node
                    // was created in or adopted into.
                    return match dom.node_document(node) {
                        Some(document) => self.wrap_node(dom, document),
                        None => Ok(JsValue::Null),
                    };
                }
                "children" | "childNodes" => {
                    self.ensure_heap_capacity(1)?;
                    let elements_only = property == "children";
                    return Ok(JsValue::Object(
                        self.realm.child_collection_wrapper(node, elements_only),
                    ));
                }
                property if window_reflecting_body_handler(dom, node, property) => {
                    // A body's forwarded handler is the Window's own handler.
                    let window = if property == "onload" {
                        let Some(realm) = dom
                            .node_document(node)
                            .and_then(|document| self.realm_of_document(document))
                        else {
                            return Ok(JsValue::Null);
                        };
                        self.realm.global_of(realm)
                    } else {
                        self.realm.global_object()
                    };
                    return Ok(self
                        .realm
                        .get_property(window, property)
                        .unwrap_or(JsValue::Null));
                }
                property if property.starts_with("on") && property.len() > 2 => {
                    let event_type = property[2..].to_ascii_lowercase();
                    return Ok(self
                        .event_handlers
                        .get(&node)
                        .and_then(|handlers| handlers.get(&event_type))
                        .copied()
                        .map_or(JsValue::Null, JsValue::Object));
                }
                "complete" | "naturalWidth" | "naturalHeight"
                    if super::nested::is_html_element(dom, node, "img") =>
                {
                    // HTML §4.8.4: `complete` is false only while the image is
                    // still loading; an element with no source is complete.
                    let state = dom.image_state(node);
                    return Ok(match property {
                        "complete" => {
                            JsValue::Boolean(!matches!(state, render_dom::ImageLoadState::Pending))
                        }
                        "naturalWidth" => JsValue::Number(match state {
                            render_dom::ImageLoadState::Loaded { width, .. } => f64::from(width),
                            _ => 0.0,
                        }),
                        _ => JsValue::Number(match state {
                            render_dom::ImageLoadState::Loaded { height, .. } => f64::from(height),
                            _ => 0.0,
                        }),
                    });
                }
                "paused" | "ended" | "currentTime" | "duration" | "readyState" | "volume"
                | "networkState" | "currentSrc" | "seeking" | "error" | "videoWidth"
                | "videoHeight" | "playbackRate" | "muted" | "autoplay" | "loop" | "controls"
                    if super::nested::is_html_element(dom, node, "video")
                        || super::nested::is_html_element(dom, node, "audio") =>
                {
                    let boolean_attribute =
                        |name: &str| dom.attribute(node, name).ok().flatten().is_some();
                    return Ok(match property {
                        "paused" => JsValue::Boolean(true),
                        "ended" | "seeking" => JsValue::Boolean(false),
                        "loop" => JsValue::Boolean(boolean_attribute("loop")),
                        "error" => JsValue::Null,
                        "currentSrc" => JsValue::String("".into()),
                        "muted" => JsValue::Boolean(boolean_attribute("muted")),
                        "autoplay" => JsValue::Boolean(boolean_attribute("autoplay")),
                        "controls" => JsValue::Boolean(boolean_attribute("controls")),
                        "currentTime" | "readyState" | "networkState" | "videoWidth"
                        | "videoHeight" => JsValue::Number(0.0),
                        "duration" => JsValue::Number(f64::NAN),
                        "volume" | "playbackRate" => JsValue::Number(1.0),
                        _ => JsValue::Undefined,
                    });
                }
                property if node_attribute_property(property).is_some() => {
                    let attribute = node_attribute_property(property).expect("checked above");
                    if node_boolean_property(property) {
                        return Ok(JsValue::Boolean(dom.attribute(node, attribute)?.is_some()));
                    }
                    if property == "type"
                        && let Some(NodeKind::Element(element)) =
                            dom.node(node).map(render_dom::Node::kind)
                        && element.namespace == render_dom::Namespace::Html
                        && let Some(value) =
                            html_element_type(&element.local_name, dom.attribute(node, attribute)?)
                    {
                        return Ok(JsValue::String(value.into()));
                    }
                    return Ok(JsValue::String(
                        (dom.attribute(node, attribute)?
                            .unwrap_or_default()
                            .to_owned())
                        .into(),
                    ));
                }
                _ => {}
            },
            Some(ObjectHost::NamedNodeMap(node)) => {
                let attributes = match dom.node(node).map(render_dom::Node::kind) {
                    Some(NodeKind::Element(element)) => &element.attributes,
                    _ => &Vec::new(),
                };
                if property == "length" {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "attribute counts stay far below any precision boundary"
                    )]
                    return Ok(JsValue::Number(attributes.len() as f64));
                }
                if is_canonical_index(property)
                    && let Ok(index) = property.parse::<usize>()
                {
                    return match attributes.get(index) {
                        Some(attribute) => {
                            self.ensure_heap_capacity(1)?;
                            Ok(JsValue::Object(self.realm.attr_wrapper(node, attribute)))
                        }
                        None => Ok(JsValue::Undefined),
                    };
                }
                // Legacy named properties do not override prototype methods
                // such as item/getNamedItem. If no named attribute exists,
                // let the normal property lookup return undefined.
                if inherited.is_none()
                    && let Some(attribute) = attributes
                        .iter()
                        .find(|candidate| candidate.has_qualified_name(property))
                {
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(self.realm.attr_wrapper(node, attribute)));
                }
            }
            Some(ObjectHost::Attr {
                owner,
                namespace,
                local_name,
                prefix,
            }) => {
                let current = dom.attribute_ns_record(owner, namespace.as_deref(), &local_name)?;
                match property {
                    "nodeType" => return Ok(JsValue::Number(2.0)),
                    "name" | "nodeName" => {
                        return Ok(JsValue::String(
                            crate::runtime::builtins::dom::qualified_attr_name(
                                current,
                                &local_name,
                                prefix.as_deref(),
                            )
                            .into(),
                        ));
                    }
                    "value" | "nodeValue" | "textContent" => {
                        return Ok(JsValue::String(
                            current
                                .map_or_else(String::new, |attribute| attribute.value.clone())
                                .into(),
                        ));
                    }
                    "namespaceURI" => {
                        return Ok(
                            namespace.map_or(JsValue::Null, |uri| JsValue::String(uri.into()))
                        );
                    }
                    "localName" => return Ok(JsValue::String(local_name.into())),
                    "prefix" => {
                        let value =
                            current.map_or(prefix.as_deref(), |attr| attr.prefix.as_deref());
                        return Ok(value.map_or(JsValue::Null, |prefix| {
                            JsValue::String(prefix.to_owned().into())
                        }));
                    }
                    "specified" => return Ok(JsValue::Boolean(true)),
                    _ => {}
                }
            }
            Some(ObjectHost::ClassList(node)) => match property {
                "length" => {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "class-list sizes are far below any precision boundary"
                    )]
                    let length = Self::class_list_tokens(dom, node)?.len() as f64;
                    return Ok(JsValue::Number(length));
                }
                "value" => {
                    return Ok(JsValue::String((Self::class_list_value(dom, node)?).into()));
                }
                index if is_canonical_index(index) => {
                    let tokens = Self::class_list_tokens(dom, node)?;
                    let token = index
                        .parse::<usize>()
                        .ok()
                        .and_then(|position| tokens.get(position));
                    return Ok(token.map_or(JsValue::Undefined, |token| {
                        JsValue::String((token.clone()).into())
                    }));
                }
                _ => {}
            },
            Some(ObjectHost::DataSet(node)) => {
                // DOMStringMap named-property visibility: only members whose
                // mapped `data-*` attribute exists shadow the ordinary
                // prototype-chain lookup; everything else falls through.
                if let Some(value) = JsRuntime::dataset_member_attribute_value(dom, node, property)?
                {
                    return Ok(JsValue::String((value).into()));
                }
            }
            Some(ObjectHost::CssStyleDeclaration(node)) => {
                if property == "cssText" {
                    let declarations = self.inline_declarations_cached(dom, node);
                    let text = declarations
                        .iter()
                        .map(|(name, value, important)| {
                            if *important {
                                format!("{name}: {value} !important;")
                            } else {
                                format!("{name}: {value};")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    return Ok(JsValue::String((text).into()));
                }
                if property == "length" || property.parse::<usize>().is_ok() {
                    let declarations = self.inline_declarations_cached(dom, node);
                    if property == "length" {
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "declaration counts are far below any precision boundary"
                        )]
                        let length = declarations.len() as f64;
                        return Ok(JsValue::Number(length));
                    }
                    if let Ok(index) = property.parse::<usize>() {
                        return Ok(match declarations.get(index) {
                            Some((name, _, _)) => JsValue::String((name.clone()).into()),
                            None => JsValue::Undefined,
                        });
                    }
                }
                // camelCase member access maps to kebab-case properties, but
                // the interface's methods always take precedence.
                if !STYLE_METHOD_PROPERTIES.contains(&property) {
                    let css_name = css_prop_from_member(property);
                    if !css_name.starts_with("--") && cssom_property_name_supported(&css_name) {
                        return Ok(JsValue::String(
                            self.declared_property_value(dom, node, &css_name).into(),
                        ));
                    }
                }
            }
            Some(ObjectHost::ComputedStyleDeclaration { node, pseudo }) => {
                // CSSOM's computed declaration is read-only. `cssText` is the
                // empty string rather than a serialization of every property.
                if property == "cssText" {
                    return Ok(JsValue::String((String::new()).into()));
                }
                if property == "parentRule" {
                    return Ok(JsValue::Null);
                }
                let names = if property == "length" || property.parse::<usize>().is_ok() {
                    Some(self.computed_style_property_names(dom, node, pseudo))
                } else {
                    None
                };
                if property == "length" {
                    let names = names.unwrap_or_default();
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "declaration counts are far below any precision boundary"
                    )]
                    let length = names.len() as f64;
                    return Ok(JsValue::Number(length));
                }
                if let Ok(index) = property.parse::<usize>() {
                    let names = names.unwrap_or_default();
                    return Ok(match names.get(index) {
                        Some(name) => JsValue::String((name.clone()).into()),
                        None => JsValue::Undefined,
                    });
                }
                // camelCase member access maps to kebab-case properties, but
                // the interface's methods always take precedence.
                if !STYLE_METHOD_PROPERTIES.contains(&property) {
                    let css_name = css_prop_from_member(property);
                    if is_valid_property_name(&css_name) {
                        return Ok(JsValue::String(
                            (self.computed_property_value(dom, node, pseudo, &css_name)).into(),
                        ));
                    }
                }
            }
            // CSSOM §6.4: the members of a style sheet. `cssRules` is the
            // live rule list; `ownerNode`, `href`, `type` and `title` come
            // from the element that owns the sheet.
            Some(ObjectHost::ConstructedCssStyleSheet(node)) => match property {
                "ownerNode" | "ownerRule" | "href" | "parentStyleSheet" => {
                    return Ok(JsValue::Null);
                }
                "cssRules" | "rules" => {
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(self.realm.css_rule_list_wrapper(node)));
                }
                "type" => return Ok(JsValue::String("text/css".into())),
                "title" => return Ok(JsValue::String(String::new().into())),
                _ => {}
            },
            Some(ObjectHost::CssStyleSheet(node)) => match property {
                "ownerNode" => return self.wrap_node(dom, node),
                "ownerRule" => return Ok(JsValue::Null),
                "cssRules" | "rules" => {
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(self.realm.css_rule_list_wrapper(node)));
                }
                "href" => {
                    // A `<style>` sheet has no URL; a stylesheet `<link>` does,
                    // resolved against the document base URL (CSSOM §6.4).
                    let is_link = matches!(
                        dom.node(node).map(render_dom::Node::kind),
                        Some(render_dom::NodeKind::Element(element))
                            if element.local_name == "link"
                    );
                    let href = if is_link {
                        dom.attribute(node, "href").ok().flatten()
                    } else {
                        None
                    };
                    return Ok(match href {
                        Some(href) => {
                            let base = self.document_url_string();
                            let resolved = url::Url::parse(&base)
                                .ok()
                                .and_then(|base| base.join(href).ok())
                                .map_or_else(|| href.to_owned(), |url| url.to_string());
                            JsValue::String(JsString::from(resolved))
                        }
                        None => JsValue::Null,
                    });
                }
                "type" => {
                    let value = dom
                        .attribute(node, "type")
                        .ok()
                        .flatten()
                        .unwrap_or("text/css");
                    return Ok(JsValue::String(JsString::from(value)));
                }
                "title" => {
                    let value = dom.attribute(node, "title").ok().flatten().unwrap_or("");
                    return Ok(JsValue::String(JsString::from(value)));
                }
                _ => {}
            },
            // CSSOM §6.7: the `length` and indexed members of a rule list.
            Some(ObjectHost::CssRuleList(node)) => {
                let rules = self.style_sheet_rules(dom, node)?;
                if property == "length" {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "rule counts stay far below any precision boundary"
                    )]
                    let length = rules.len() as f64;
                    return Ok(JsValue::Number(length));
                }
                if let Ok(index) = property.parse::<usize>() {
                    if index >= rules.len() {
                        return Ok(JsValue::Undefined);
                    }
                    let interface =
                        crate::runtime::builtins::style::css_rule_interface(&rules[index]);
                    self.ensure_heap_capacity(1)?;
                    return Ok(JsValue::Object(
                        self.realm.css_rule_wrapper(node, index, interface),
                    ));
                }
            }
            // CSSOM §6.3: a top-level rule's text and type.
            Some(ObjectHost::CssRule { owner, index }) => {
                let rules = self.style_sheet_rules(dom, owner)?;
                match property {
                    "cssText" => {
                        return Ok(rules.get(index).map_or(JsValue::Null, |rule| {
                            JsValue::String(JsString::from(rule.clone()))
                        }));
                    }
                    "type" => {
                        let code = rules.get(index).map_or(0.0, |rule| {
                            crate::runtime::builtins::style::css_rule_type_code(rule)
                        });
                        return Ok(JsValue::Number(code));
                    }
                    "parentStyleSheet" => {
                        self.ensure_heap_capacity(1)?;
                        return Ok(JsValue::Object(self.realm.style_sheet_wrapper(owner)));
                    }
                    "parentRule" => return Ok(JsValue::Null),
                    "selectorText" => {
                        let selector = rules.get(index).and_then(|rule| {
                            rule.split_once('{').map(|(selector, _)| selector.trim())
                        });
                        return Ok(selector.map_or(JsValue::Null, |selector| {
                            JsValue::String(JsString::from(selector.to_owned()))
                        }));
                    }
                    _ => {}
                }
            }
            Some(ObjectHost::TypedArray { kind, .. }) if property == "BYTES_PER_ELEMENT" => {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "element sizes are tiny integers"
                )]
                return Ok(JsValue::Number(kind.element_size() as f64));
            }
            Some(ObjectHost::StringPrimitive(text)) => {
                // A String wrapper's indexed properties and `length` are code-unit
                // views of the hosted value (ECMA-262 10.4.3.5).
                match property {
                    "length" => {
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "string lengths stay far below any precision boundary"
                        )]
                        let length = text.len() as f64;
                        return Ok(JsValue::Number(length));
                    }
                    _ => {
                        if let Ok(index) = property.parse::<usize>() {
                            return Ok(text.unit_at(index).map_or(JsValue::Undefined, |unit| {
                                JsValue::String(JsString::from_unit(unit))
                            }));
                        }
                    }
                }
                // Method access falls through to the table below and binds
                // to this wrapper instance.
            }
            // Web Storage: `length` is the live entry count and the numeric
            // slots are the stored values, both provided by the area's own
            // property table (WHATWG HTML §11.2.3).
            Some(ObjectHost::Storage) => {
                if property == "length" {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "entry counts stay far below any precision boundary"
                    )]
                    let length = self
                        .realm
                        .own_property_names(object)
                        .map_or(0, |keys| keys.len());
                    return Ok(JsValue::Number(length as f64));
                }
                if property.parse::<usize>().is_ok() {
                    return Ok(self
                        .realm
                        .own_property(object, property)
                        .map_or(JsValue::Null, |descriptor| descriptor.value));
                }
            }
            _ => {}
        }
        // Precedence for every host: a property found on a real interface
        // prototype (anything above `Object.prototype`) wins, so pages and
        // polyfills can override `Promise.prototype.then`,
        // `Function.prototype.call`, and friends. Only when the chain holds
        // nothing but `Object.prototype`'s generic members do the synthesized
        // host methods apply; the final read goes through [[Get]].
        if let Some((descriptor, holder)) = &inherited
            && *holder != self.realm.object_prototype_id()
        {
            // The chain walk already found the data value; only an accessor
            // has to run through [[Get]] again.
            if descriptor.is_accessor() {
                return self.get_value(dom, object, property);
            }
            return Ok(descriptor.value.clone());
        }
        let function = match (self.realm.host(object), property) {
            (Some(ObjectHost::Promise(_)), "then") => Some(NativeFunction::PromiseThen),
            (Some(ObjectHost::Promise(_)), "catch") => Some(NativeFunction::PromiseCatch),
            (_, "addEventListener") if object == self.realm.global_object() => {
                Some(NativeFunction::AddEventListener)
            }
            (_, "removeEventListener") if object == self.realm.global_object() => {
                Some(NativeFunction::RemoveEventListener)
            }
            (Some(ObjectHost::Document(_)), "getElementById") => {
                Some(NativeFunction::GetElementById)
            }
            (Some(ObjectHost::Document(_)), "elementFromPoint") => {
                Some(NativeFunction::DocumentElementFromPoint)
            }
            (Some(ObjectHost::Document(_)), "elementsFromPoint") => {
                Some(NativeFunction::DocumentElementsFromPoint)
            }
            (Some(ObjectHost::Node(_)), "scrollIntoView") => Some(NativeFunction::ScrollIntoView),
            (Some(ObjectHost::Document(_) | ObjectHost::Node(_)), "querySelector") => {
                Some(NativeFunction::QuerySelector)
            }
            (Some(ObjectHost::Document(_) | ObjectHost::Node(_)), "querySelectorAll") => {
                Some(NativeFunction::QuerySelectorAll)
            }
            (Some(ObjectHost::Document(_) | ObjectHost::Node(_)), "getElementsByTagName") => {
                Some(NativeFunction::GetElementsByTagName)
            }
            (Some(ObjectHost::Document(_) | ObjectHost::Node(_)), "getElementsByClassName") => {
                Some(NativeFunction::GetElementsByClassName)
            }
            (Some(ObjectHost::Document(_)), "createTextNode") => {
                Some(NativeFunction::CreateTextNode)
            }
            (Some(ObjectHost::Document(_)), "createRange") => {
                Some(NativeFunction::Range(crate::value::RangeOp::CreateRange))
            }
            (Some(ObjectHost::Document(_)), "createComment") => Some(NativeFunction::CreateComment),
            (Some(ObjectHost::Document(_)), "createDocumentFragment") => {
                Some(NativeFunction::CreateDocumentFragment)
            }
            (Some(ObjectHost::Document(_)), "createEvent") => Some(NativeFunction::CreateEvent),
            (Some(ObjectHost::Document(_)), "write") => Some(NativeFunction::DocumentWrite),
            (Some(ObjectHost::Document(_)), "writeln") => Some(NativeFunction::DocumentWriteln),
            (Some(ObjectHost::Document(_)), "open") => Some(NativeFunction::DocumentOpen),
            (Some(ObjectHost::Document(_)), "close") => Some(NativeFunction::DocumentClose),
            (Some(ObjectHost::Node(_)), "compareDocumentPosition") => {
                Some(NativeFunction::CompareDocumentPosition)
            }
            (Some(ObjectHost::Node(_)), "show") => Some(NativeFunction::DialogShow),
            (Some(ObjectHost::Node(_)), "showModal") => Some(NativeFunction::DialogShowModal),
            (Some(ObjectHost::Node(_)), "requestClose") => Some(NativeFunction::DialogRequestClose),
            (Some(ObjectHost::NamedNodeMap(_)), "item") => Some(NativeFunction::NamedMapItem),
            (Some(ObjectHost::NamedNodeMap(_)), "getNamedItem") => {
                Some(NativeFunction::NamedMapGetNamedItem)
            }
            (Some(ObjectHost::Attr { .. }), "getName") => Some(NativeFunction::AttrGetName),
            (Some(ObjectHost::Attr { .. }), "getValue") => Some(NativeFunction::AttrGetValue),
            (Some(ObjectHost::Document(_)), "createElementNS") => {
                Some(NativeFunction::CreateElementNs)
            }
            (Some(ObjectHost::Document(_)), "createCDATASection") => {
                Some(NativeFunction::CreateCdataSection)
            }
            (Some(ObjectHost::Document(_)), "createProcessingInstruction") => {
                Some(NativeFunction::CreateProcessingInstruction)
            }
            (Some(ObjectHost::Document(_)), "importNode") => Some(NativeFunction::ImportNode),
            (Some(ObjectHost::Document(_)), "adoptNode") => Some(NativeFunction::AdoptNode),
            (Some(ObjectHost::Document(_) | ObjectHost::Node(_)), "getElementsByTagNameNS") => {
                Some(NativeFunction::GetElementsByTagNameNs)
            }
            (Some(ObjectHost::Document(_) | ObjectHost::Node(_)), "addEventListener") => {
                Some(NativeFunction::AddEventListener)
            }
            (Some(ObjectHost::Document(_) | ObjectHost::Node(_)), "removeEventListener") => {
                Some(NativeFunction::RemoveEventListener)
            }
            (Some(ObjectHost::Document(_) | ObjectHost::Node(_)), "dispatchEvent") => {
                Some(NativeFunction::DispatchEvent)
            }
            (Some(ObjectHost::Node(_)), "appendChild") => Some(NativeFunction::AppendChild),
            (Some(ObjectHost::Node(_)), "removeChild") => Some(NativeFunction::RemoveChild),
            (Some(ObjectHost::Node(_)), "insertBefore") => Some(NativeFunction::InsertBefore),
            (Some(ObjectHost::Node(_)), "contains") => Some(NativeFunction::Contains),
            (Some(ObjectHost::Node(_)), "matches") => Some(NativeFunction::Matches),
            (Some(ObjectHost::Node(_)), "click") => Some(NativeFunction::Click),
            (Some(ObjectHost::Node(_)), "focus") => Some(NativeFunction::Focus),
            (Some(ObjectHost::Node(_)), "blur") => Some(NativeFunction::Blur),
            (Some(ObjectHost::Node(_)), "getBoundingClientRect") => {
                Some(NativeFunction::GetBoundingClientRect)
            }
            (Some(ObjectHost::Node(_)), "getClientRects") => Some(NativeFunction::GetClientRects),
            (Some(ObjectHost::CssStyleDeclaration(_)), "getPropertyValue") => {
                Some(NativeFunction::StyleGetProperty)
            }
            (
                Some(
                    ObjectHost::CssStyleDeclaration(_)
                    | ObjectHost::ComputedStyleDeclaration { .. },
                ),
                "getPropertyPriority",
            ) => Some(NativeFunction::StyleGetPropertyPriority),
            (Some(ObjectHost::CssStyleDeclaration(_)), "setProperty") => {
                Some(NativeFunction::StyleSetProperty)
            }
            (Some(ObjectHost::CssStyleDeclaration(_)), "removeProperty") => {
                Some(NativeFunction::StyleRemoveProperty)
            }
            (Some(ObjectHost::CssStyleDeclaration(_)), "item") => Some(NativeFunction::StyleItem),
            (Some(ObjectHost::ComputedStyleDeclaration { .. }), "getPropertyValue") => {
                Some(NativeFunction::StyleGetProperty)
            }
            (Some(ObjectHost::ComputedStyleDeclaration { .. }), "setProperty") => {
                Some(NativeFunction::StyleSetProperty)
            }
            (Some(ObjectHost::ComputedStyleDeclaration { .. }), "removeProperty") => {
                Some(NativeFunction::StyleRemoveProperty)
            }
            (Some(ObjectHost::ComputedStyleDeclaration { .. }), "item") => {
                Some(NativeFunction::StyleItem)
            }
            (
                Some(ObjectHost::CssStyleSheet(_) | ObjectHost::ConstructedCssStyleSheet(_)),
                "insertRule",
            ) => Some(NativeFunction::StyleSheetInsertRule),
            (
                Some(ObjectHost::CssStyleSheet(_) | ObjectHost::ConstructedCssStyleSheet(_)),
                "deleteRule",
            ) => Some(NativeFunction::StyleSheetDeleteRule),
            (
                Some(ObjectHost::CssStyleSheet(_) | ObjectHost::ConstructedCssStyleSheet(_)),
                "replaceSync",
            ) => Some(NativeFunction::StyleSheetReplaceSync),
            (
                Some(ObjectHost::CssStyleSheet(_) | ObjectHost::ConstructedCssStyleSheet(_)),
                "replace",
            ) => Some(NativeFunction::StyleSheetReplace),
            (Some(ObjectHost::CssRuleList(_)), "item") => Some(NativeFunction::CssRuleListItem),
            (Some(ObjectHost::RegExp(_)), "exec") => Some(NativeFunction::RegExpExec),
            (Some(ObjectHost::RegExp(_)), "test") => Some(NativeFunction::RegExpTest),
            (Some(ObjectHost::RegExp(_)), "toString") => Some(NativeFunction::RegExpToString),
            (Some(ObjectHost::Blob { .. }), "text") => Some(NativeFunction::BlobText),
            (Some(ObjectHost::Blob { .. }), "arrayBuffer") => Some(NativeFunction::BlobArrayBuffer),
            (Some(ObjectHost::Blob { .. }), "slice") => Some(NativeFunction::BlobSlice),
            (Some(ObjectHost::UrlConstructor), "createObjectURL") => {
                Some(NativeFunction::UrlCreateObjectUrl)
            }
            (Some(ObjectHost::UrlConstructor), "revokeObjectURL") => {
                Some(NativeFunction::UrlRevokeObjectUrl)
            }
            (Some(ObjectHost::ResizeObserver { .. }), "observe") => {
                Some(NativeFunction::ResizeObserve)
            }
            (Some(ObjectHost::ResizeObserver { .. }), "unobserve") => {
                Some(NativeFunction::ResizeUnobserve)
            }
            (Some(ObjectHost::ResizeObserver { .. }), "disconnect") => {
                Some(NativeFunction::ResizeDisconnect)
            }
            (Some(ObjectHost::ResizeObserver { .. }), "takeRecords") => {
                Some(NativeFunction::ResizeTakeRecords)
            }
            (Some(ObjectHost::MutationObserver { .. }), "observe") => {
                Some(NativeFunction::MutationObserve)
            }
            (Some(ObjectHost::MutationObserver { .. }), "disconnect") => {
                Some(NativeFunction::MutationDisconnect)
            }
            (Some(ObjectHost::MutationObserver { .. }), "takeRecords") => {
                Some(NativeFunction::MutationTakeRecords)
            }
            _ => None,
        };
        if let Some(function) = function {
            self.ensure_heap_capacity(1)?;
            return Ok(JsValue::Object(self.realm.bound_function(function, object)));
        }
        // Named properties (HTML §7.4.4, §3.1.5) sit below every property of the
        // chain, so they answer only when the chain holds no property of this name.
        if inherited.is_none()
            && let Some(value) = self.named_access_value(dom, object, property)?
        {
            return Ok(value);
        }
        // Inherited prototype members come last so host interfaces keep
        // precedence over `Object.prototype` fallbacks. The pure chain walk
        // above cannot invoke accessors, so the final read goes through
        // [[Get]].
        self.get_value(dom, object, property)
    }

    /// Writes the engine performs natively on a node (`innerHTML`, `id`,
    /// `className`, ...) are where custom element reactions have to be
    /// observed. The prelude installs [`CUSTOM_ELEMENT_REACTION`] with the
    /// first `customElements.define`, so a page without one pays one lookup.
    pub(super) fn set_member(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        property: &str,
        value: JsValue,
    ) -> Result<(), JsError> {
        let reacts = match self.realm.host(object) {
            Some(ObjectHost::Node(node)) => {
                matches!(property, "innerHTML" | "outerHTML" | "textContent")
                    || Self::reflected_attribute(dom, node, property).is_some()
                    || is_hyperlink_component(dom, node, property)
                    || node_attribute_property(property).is_some()
            }
            _ => false,
        };
        if !reacts {
            return self.set_member_native(dom, object, property, value);
        }
        let hook = match self.realm.global(CUSTOM_ELEMENT_REACTION) {
            Some(JsValue::Object(hook)) => hook,
            _ => return self.set_member_native(dom, object, property, value),
        };
        let property_name = JsValue::String((property.to_owned()).into());
        let after = self.call(dom, hook, &[JsValue::Object(object), property_name])?;
        self.set_member_native(dom, object, property, value)?;
        if let JsValue::Object(after) = after {
            self.call(dom, after, &[])?;
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_lines,
        reason = "host-object write paths each need their own arm"
    )]
    fn set_member_native(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        property: &str,
        value: JsValue,
    ) -> Result<(), JsError> {
        self.consume_step()?;
        if matches!(self.realm.host_ref(object), Some(ObjectHost::Proxy { .. })) {
            return self.proxy_set(dom, object, property, value);
        }
        // An indexed or named member of a form or a collection is read-only
        // (WebIDL §3.9): a write to it is refused, which throws in strict code.
        if self.exotic_member(dom, object, property)?.is_some() {
            if self.code_is_strict() {
                return Err(JsError::type_error(format!(
                    "cannot assign to read only property '{property}'"
                )));
            }
            return Ok(());
        }
        // ECMA-262 10.4.5.5 [[Set]] with the typed array as its own receiver: a
        // canonical numeric key writes through TypedArraySetElement and never
        // creates a property, so the write always succeeds.
        if self.realm.typed_key(object, property) != TypedKey::Ordinary {
            return self.typed_array_set_element(dom, object, property, &value);
        }
        let location_base = match self.realm.host(object) {
            Some(ObjectHost::Location(url)) => Some(url.as_ref().clone()),
            _ => None,
        };
        // `document.cookie = "name=value"`: store in the JS-visible jar.
        if property == "cookie"
            && matches!(self.realm.host_ref(object), Some(ObjectHost::Document(_)))
        {
            self.js_cookie_store(&(value.to_js_string()).to_lossy());
            return Ok(());
        }
        if let (Some(ObjectHost::Document(document)), "title") = (self.realm.host(object), property)
        {
            let text = (value.to_js_string()).to_lossy();
            return self.set_document_title(dom, document, text);
        }
        if let (Some(ObjectHost::Document(document)), true) =
            (self.realm.host(object), is_document_colour(property))
        {
            return self.write_document_colour(dom, document, property, &value);
        }
        if let Some(base) = location_base {
            if property == "href"
                && self
                    .realm
                    .own_property(object, property)
                    .is_some_and(|d| d.is_accessor())
            {
                return self.set_value(dom, object, property, value);
            }
            if matches!(
                property,
                "href" | "protocol" | "host" | "hostname" | "port" | "pathname" | "search" | "hash"
            ) {
                self.assign_location_component(&base, property, &value)?;
                return Ok(());
            }
            return Err(JsError::type_error(format!(
                "Location property {property:?} is read-only; navigation is owned by the embedding browser"
            )));
        }
        if let (Some(ObjectHost::Node(node) | ObjectHost::Document(node)), "nodeValue" | "data") =
            (self.realm.host(object), property)
            && (property == "nodeValue"
                || crate::runtime::builtins::dom_character_data::character_data(dom, node)
                    .is_some())
        {
            // CharacterData.data is LegacyNullToEmptyString; Node.nodeValue
            // is a nullable DOMString, for which undefined also means null.
            let data = if matches!(value, JsValue::Null)
                || (property == "nodeValue" && matches!(value, JsValue::Undefined))
            {
                String::new()
            } else {
                self.to_string_value(dom, &value)?.to_lossy()
            };
            if crate::runtime::builtins::dom_character_data::character_data(dom, node).is_some() {
                dom.set_character_data(node, data)?;
            }
            return Ok(());
        }
        if let (Some(ObjectHost::ClassList(node)), "value") = (self.realm.host(object), property) {
            dom.set_attribute(node, "class", (value.to_js_string()).to_lossy())?;
            return Ok(());
        }
        if let Some(ObjectHost::Node(node) | ObjectHost::Document(node)) = self.realm.host(object)
            && (property == "textContent"
                || (property == "text" && Self::is_script_element(dom, node)))
        {
            let text = if property == "textContent"
                && matches!(value, JsValue::Null | JsValue::Undefined)
            {
                String::new()
            } else {
                self.to_string_value(dom, &value)?.to_lossy()
            };
            return self.set_text_content(dom, node, text);
        }
        if let (Some(ObjectHost::Node(node)), "innerHTML" | "outerHTML") =
            (self.realm.host(object), property)
        {
            let source = match &value {
                JsValue::Null | JsValue::Undefined => String::new(),
                other => (other.to_js_string()).to_lossy(),
            };
            if property == "innerHTML" {
                return self.set_inner_html(dom, node, &source);
            }
            return self.set_outer_html(dom, node, &source);
        }
        if matches!(
            self.realm.host_ref(object),
            Some(ObjectHost::ComputedStyleDeclaration { .. })
        ) {
            // CSSOM computed declarations are read-only: assignment is a
            // silent no-op, whether it names `cssText` or a camelCase member.
            return Ok(());
        }
        if let Some(ObjectHost::CssStyleDeclaration(node)) = self.realm.host(object) {
            if property == "cssText" {
                let source = value.to_js_string();
                self.replace_inline_css_text(dom, node, &source.to_lossy())?;
                return Ok(());
            }
            // camelCase member assignment maps to kebab-case properties, but
            // the interface's methods always take precedence.
            if !STYLE_METHOD_PROPERTIES.contains(&property) {
                let css_name = css_prop_from_member(property);
                if !css_name.starts_with("--") && cssom_property_name_supported(&css_name) {
                    let css_value = if matches!(value, JsValue::Null) {
                        String::new()
                    } else {
                        self.to_string_value(dom, &value)?.to_lossy()
                    };
                    self.set_inline_property(dom, node, &css_name, &css_value, "")?;
                    return Ok(());
                }
            }
        }
        match self.realm.host(object) {
            Some(ObjectHost::Array) => {
                if property == "length" {
                    // A refused ArraySetLength is `[[Set]]` returning false: a
                    // `TypeError` in strict code, and silent otherwise.
                    if !self.set_array_length_value(dom, object, &value)? && self.code_is_strict() {
                        return Err(JsError::type_error("cannot assign to array length"));
                    }
                    return Ok(());
                }
                if let Some(index) = array_index(property) {
                    // A custom prototype may absorb the write before
                    // ArraySetLength, even when the receiver has a hole.
                    if self.realm.numeric_prototype_risk()
                        && !self.realm.has_own_string_key(object, property)
                    {
                        let name = PropertyName::String(property.to_owned());
                        return if self.set_property_checked(dom, object, &name, value)? {
                            Ok(())
                        } else {
                            Self::failed_set(self.code_is_strict(), property)
                        };
                    }
                    // ECMA-262 10.1.9.2: an accessor at this index, own or
                    // inherited, runs its setter instead of storing a value; one
                    // without a setter refuses the write.
                    if let Some(accessor) = self
                        .realm
                        .get_descriptor(object, property)
                        .filter(crate::value::PropertyDescriptor::is_accessor)
                    {
                        if accessor.setter.is_none() {
                            return Self::failed_set(self.code_is_strict(), property);
                        }
                        return self.set_value(dom, object, property, value);
                    }
                    if !self.realm.set_property_str(object, property, value) {
                        return Self::failed_set(self.code_is_strict(), property);
                    }
                    let length = self.array_length(object)?;
                    if index >= length {
                        let next_length = index.checked_add(1).ok_or_else(|| {
                            JsError::type_error("array length exceeds the supported range")
                        })?;
                        self.set_array_length(object, next_length)?;
                    }
                    return Ok(());
                }
            }
            Some(ObjectHost::Node(node)) => {
                // CSSOM `ElementCSSInlineStyle.style` is `[PutForwards=cssText]`:
                // assigning a string replaces the inline declarations. Without
                // this, `element.style = "height: 16px"` created an own data
                // property that shadowed the declaration object, so the size
                // never reached the attribute (Bing's Preact-rendered arrow SVG
                // stayed at its default 100% and blew the trend rail up to a
                // full-page strip).
                if property == "style" {
                    let source = value.to_js_string();
                    self.replace_inline_css_text(dom, node, &source.to_lossy())?;
                    return Ok(());
                }
                if property == "className" {
                    return Ok(dom.set_attribute(
                        node,
                        "class",
                        value.to_js_string().to_lossy(),
                    )?);
                }
                if window_reflecting_body_handler(dom, node, property) {
                    // Assigning a body's forwarded handler assigns the Window's
                    // handler. As for every event handler, null clears it and any
                    // other value must be callable (WebIDL callback conversion).
                    let handler = match value {
                        JsValue::Null | JsValue::Undefined => JsValue::Null,
                        value => {
                            JsValue::Object(Self::require_callable_object(&value, &self.realm)?)
                        }
                    };
                    if property == "onload" {
                        if let Some(realm) = dom
                            .node_document(node)
                            .and_then(|document| self.realm_of_document(document))
                        {
                            let window = self.realm.global_of(realm);
                            self.realm.set_property_str(window, property, handler);
                            self.window_load_idl_changed(realm)?;
                        }
                    } else {
                        let window = self.realm.global_object();
                        self.realm.set_property_str(window, property, handler);
                    }
                    return Ok(());
                }
                if property.starts_with("on") && property.len() > 2 {
                    let event_type = property[2..].to_ascii_lowercase();
                    match value {
                        JsValue::Null | JsValue::Undefined => {
                            if let Some(handlers) = self.event_handlers.get_mut(&node) {
                                handlers.remove(&event_type);
                            }
                        }
                        value => {
                            let callback = Self::require_callable_object(&value, &self.realm)?;
                            self.event_handlers
                                .entry(node)
                                .or_default()
                                .insert(event_type, callback);
                        }
                    }
                    return Ok(());
                }
                if let Some(rule) = Self::reflected_attribute(dom, node, property) {
                    return self.write_reflected(dom, node, rule, &value);
                }
                if is_hyperlink_component(dom, node, property) {
                    let text = self.to_string_value(dom, &value)?.to_lossy();
                    return self.write_hyperlink_component(dom, node, property, &text);
                }
                if let Some(attribute) = node_attribute_property(property) {
                    if node_boolean_property(property) && !value.is_truthy() {
                        return Ok(dom.remove_attribute(node, attribute)?);
                    }
                    return Ok(dom.set_attribute(
                        node,
                        attribute,
                        value.to_js_string().to_lossy(),
                    )?);
                }
            }
            Some(ObjectHost::ClassList(node)) if property == "value" => {
                return Ok(dom.set_attribute(node, "class", value.to_js_string().to_lossy())?);
            }
            Some(ObjectHost::DataSet(node)) => {
                // DOMStringMap writes go straight to the element's `data-*`
                // attributes (stringified, like the IDL DOMString setter).
                return self.set_dataset_member(dom, node, property, &value);
            }
            // String exotic objects are ordinary apart from their virtual
            // indexed characters and `length`; writes to those are ignored,
            // but ordinary properties must be stored.
            Some(ObjectHost::StringPrimitive(text)) => {
                if property == "length" {
                    return Ok(());
                }
                if let Ok(index) = property.parse::<usize>()
                    && index < text.len()
                {
                    return Ok(());
                }
            }
            // `length` is read-only; a numeric slot writes the entry.
            Some(ObjectHost::Storage) => {
                if property == "length" {
                    return Ok(());
                }
                if property.parse::<usize>().is_ok() {
                    return if self.realm.set_property_str(
                        object,
                        property,
                        JsValue::String(value.to_js_string()),
                    ) {
                        Ok(())
                    } else {
                        Err(JsError::type_error("could not store the value"))
                    };
                }
            }
            _ => {}
        }
        self.set_value(dom, object, property, value)?;
        if property == "onload"
            && let Some(realm) = self.realm_of_global(object)
        {
            self.window_load_idl_changed(realm)?;
        }
        Ok(())
    }

    /// `IsConstructor` (§7.2.5): mirrors the constructor arms of
    /// `construct_dispatch` so callers such as `Reflect.construct` reject
    /// non-constructors with a `TypeError` before dispatching.
    pub(super) fn is_constructor(&self, object: ObjectId) -> bool {
        match self.realm.host(object) {
            Some(
                ObjectHost::ObjectConstructor
                | ObjectHost::ArrayConstructor
                | ObjectHost::StringConstructor
                | ObjectHost::NumberConstructor
                // `BigInt` has [[Construct]] and throws from it (21.2.1.1),
                // so it can be extended; a plain `new` still fails.
                | ObjectHost::BigIntConstructor
                // Symbol also has [[Construct]]; its body rejects NewTarget.
                | ObjectHost::SymbolConstructor
                | ObjectHost::BooleanConstructor
                | ObjectHost::FunctionConstructor(_)
                | ObjectHost::DateConstructor
                | ObjectHost::ErrorConstructor(_)
                | ObjectHost::AggregateErrorConstructor
                | ObjectHost::SuppressedErrorConstructor
                | ObjectHost::ShadowRealmConstructor
                | ObjectHost::DisposableStackConstructor(_)
                | ObjectHost::TemporalConstructor(_)
                | ObjectHost::IntlConstructor(_)
                | ObjectHost::PromiseConstructor
                | ObjectHost::EventConstructor
                | ObjectHost::DomConstructor
                | ObjectHost::DomNodeConstructor(_)
                | ObjectHost::DomExceptionConstructor
                | ObjectHost::DomParserConstructor
                | ObjectHost::CssStyleSheetConstructor
                | ObjectHost::ImageConstructor
                | ObjectHost::MediaSourceConstructor
                | ObjectHost::VideoConstructor
                | ObjectHost::AudioConstructor
                | ObjectHost::Canvas(crate::runtime::builtins::canvas::CanvasObject::Constructor(_))
                | ObjectHost::XmlHttpRequestConstructor
                | ObjectHost::AbortControllerConstructor
                | ObjectHost::FormDataConstructor
                | ObjectHost::ResponseConstructor
                | ObjectHost::BlobConstructor
                | ObjectHost::WorkerConstructor
                | ObjectHost::ProxyConstructor
                | ObjectHost::IntersectionObserverConstructor
                | ObjectHost::MutationObserverConstructor
                | ObjectHost::ResizeObserverConstructor
                | ObjectHost::WeakRefConstructor
                | ObjectHost::FinalizationRegistryConstructor
                | ObjectHost::CollectionConstructor(_)
                | ObjectHost::TypedArrayConstructor(_)
                | ObjectHost::RegExpConstructor
                | ObjectHost::UrlConstructor
                | ObjectHost::UrlSearchParamsConstructor
                // ArrayBuffer, DataView and the text codecs are constructors (ECMA-262 25.1.4.1, 25.2.2.1).
                | ObjectHost::ArrayBufferConstructor
                | ObjectHost::SharedArrayBufferConstructor
                | ObjectHost::DataViewConstructor
                | ObjectHost::TextEncoderConstructor
                | ObjectHost::TextDecoderConstructor,
            ) => true,
            // Both abstract constructors have [[Construct]]. A direct
            // construction throws only after argument evaluation.
            Some(ObjectHost::NativeFunction(
                NativeFunction::IteratorConstructor | NativeFunction::TypedArrayIntrinsic,
            )) => true,
            // Only ordinary functions and class constructors have [[Construct]];
            // generators and async functions do not (ECMA-262 27.3.1, 27.7.1, 15.8.1).
            Some(ObjectHost::UserFunction(index)) => {
                self.functions.get(index).is_none_or(|function| {
                    function.kind == FunctionKind::Normal
                        && !matches!(&function.class, Some(class) if !class.constructor)
                })
            }
            // A bound function is constructable exactly when its target is:
            // `IsConstructor` looks through the [[BoundFunction]] wrapper.
            Some(ObjectHost::BoundCallable { target, .. }) => self.is_constructor(target),
            // A proxy is constructable exactly when its target is (ECMA-262 10.5.13).
            Some(ObjectHost::Proxy { target, .. }) => self.is_constructor(target),
            _ => false,
        }
    }

    pub(super) fn construct(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        self.construct_with_target(dom, constructor, arguments, JsValue::Object(constructor))
    }

    // ECMA-262 Construct is also used by species constructors inside builtins.
    // Scope the target here so nested calls and abrupt completions restore it.
    pub(super) fn construct_with_target(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
        target: JsValue,
    ) -> Result<JsValue, JsError> {
        // Unlike [[Call]], [[Construct]] previously only rooted new.target
        // after resolving its lazy prototype. Constructors reached from a
        // native list or species operation have no active JS argument frame.
        let roots = self.transient_roots.len();
        let target_id = match &target {
            JsValue::Object(id) => Some(*id),
            _ => None,
        };
        // The traced new-target stack already roots this identity before
        // allocation. A distinct constructor must be kept alive separately.
        self.new_target_stack.push(target);
        if target_id != Some(constructor) {
            self.transient_roots.push(constructor);
        }
        for argument in arguments {
            self.pin_value(argument);
        }
        let result = (|| {
            if let Some(id) = target_id {
                self.ensure_function_prototype(id)?;
            }
            self.construct_in_realm(dom, constructor, arguments)
        })();
        self.new_target_stack.pop();
        self.transient_roots.truncate(roots);
        result
    }

    /// Ordinary and built-in functions enter their own realm when creating
    /// their execution context. Proxy and bound-function exotic internal
    /// methods do not create one: their checks and argument-array creation
    /// use the current caller realm, and the actual trap or target enters
    /// its realm through the ordinary call/construct path.
    fn call_execution_realm(&self, function: ObjectId) -> crate::RealmId {
        let target = self.realm.object_realm(function);
        let current = self.realm.current_realm();
        // No extra host lookup on the overwhelmingly common same-realm call.
        if target != current
            && matches!(
                self.realm.host_ref(function),
                Some(ObjectHost::Proxy { .. } | ObjectHost::BoundCallable { .. })
            )
        {
            current
        } else {
            target
        }
    }

    fn construct_in_realm(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target_realm = self.call_execution_realm(constructor);
        let caller_realm = self.realm.current_realm();
        if target_realm == caller_realm {
            return self.construct_in_current_realm(dom, constructor, arguments, caller_realm);
        }
        let previous_realm = self.realm.enter_realm(target_realm);
        let result = self.construct_in_current_realm(dom, constructor, arguments, caller_realm);
        let result = self.thrown_in_current_realm(result);
        self.realm.enter_realm(previous_realm);
        result
    }

    fn construct_in_current_realm(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
        caller_realm: crate::RealmId,
    ) -> Result<JsValue, JsError> {
        // Constructors recurse through user code just like calls; keep the
        // same depth accounting so runaway `new` chains stay bounded.
        self.consume_step()?;
        self.check_call_depth()?;
        self.calls_active = self.calls_active.saturating_add(1);
        let result = self.construct_dispatch(dom, constructor, arguments, caller_realm);
        self.calls_active = self.calls_active.saturating_sub(1);
        result
    }

    /// ECMA-262 20.2.1.1 `Function(...parameterArgs, bodyArg)`: build the
    /// corresponding function expression, parse it, and evaluate it in the
    /// global scope (the constructor never closes over the caller's locals).
    fn function_constructor(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
        kind: FunctionKind,
    ) -> Result<JsValue, JsError> {
        let mut parts = Vec::with_capacity(arguments.len());
        for argument in arguments {
            parts.push(self.to_string_value(dom, argument)?);
        }
        let body = parts.pop().unwrap_or_default();
        let prefix = match kind {
            FunctionKind::Normal => "function",
            FunctionKind::Generator => "function*",
            FunctionKind::Async => "async function",
            FunctionKind::AsyncGenerator => "async function*",
        };
        let mut source: Vec<u16> = format!("({prefix} anonymous(").encode_utf16().collect();
        for (index, parameter) in parts.iter().enumerate() {
            if index != 0 {
                source.push(u16::from(b','));
            }
            source.extend_from_slice(parameter.units());
        }
        // The lexer normalizes isolated UTF-16 surrogates to U+FFFD for
        // byte offsets, keeping their original units in a separate side table.
        // Measure each synthesized delimiter in that same coordinate space.
        let byte_length = |units: &[u16]| {
            char::decode_utf16(units.iter().copied())
                .map(|item| item.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8())
                .sum::<usize>()
        };
        source.push(u16::from(b'\n'));
        let parameters_end = byte_length(&source);
        source.extend(") {\n".encode_utf16());
        source.extend_from_slice(body.units());
        source.push(u16::from(b'\n'));
        let body_end = byte_length(&source);
        source.extend("})".encode_utf16());
        let script = crate::CompiledScript::compile_utf16_dynamic_script(
            &JsString::from_unit_vec(source),
            &self.limits,
            parameters_end,
            body_end,
        )?;
        // CreateDynamicFunction creates a function with the metadata name
        // "anonymous", not a syntactic named FunctionExpression environment.
        // The synthesized source span nevertheless contains that exact name.
        let [
            Statement::Expression(Expr::Function {
                name: Some(name),
                parameters,
                body,
                kind,
                strict,
                source,
                ..
            }),
        ] = script.statements.as_slice()
        else {
            return Err(JsError::syntax("invalid dynamic function source", 0));
        };
        if name != "anonymous" {
            return Err(JsError::syntax("invalid dynamic function name", 0));
        }
        let suspended = self.suspend_scopes();
        let environment = std::mem::take(&mut self.environment);
        let result = self.create_function(Some(name), parameters, body, *kind, *strict);
        if let Ok(value) = &result {
            self.attach_function_source(value, source);
        }
        self.environment = environment;
        self.resume_scopes(suspended);
        result
    }

    /// Evaluate `source` in the global scope, which must produce a function
    /// object. The `Function` constructor and `Array.fromAsync` both build their
    /// functions this way, so the closure never sees the caller's locals.
    pub(in crate::runtime) fn evaluate_function_source(
        &mut self,
        dom: &mut Dom,
        source: &str,
    ) -> Result<JsValue, JsError> {
        let script = crate::CompiledScript::compile(source, &self.limits)?;
        self.evaluate_compiled_function_source(dom, &script)
    }

    fn evaluate_compiled_function_source(
        &mut self,
        dom: &mut Dom,
        script: &crate::CompiledScript,
    ) -> Result<JsValue, JsError> {
        let suspended = self.suspend_scopes();
        let environment = std::mem::take(&mut self.environment);
        let result = (|| {
            self.instantiate_statements(&script.statements)?;
            match self.evaluate_statements(dom, &script.statements)? {
                Completion::Normal(value @ JsValue::Object(_)) => Ok(value),
                _ => Err(JsError::syntax(
                    "function source did not produce a function",
                    0,
                )),
            }
        })();
        self.environment = environment;
        self.resume_scopes(suspended);
        result
    }

    /// ECMA-262 `GetPrototypeFromConstructor`: use the observable [[Get]]
    /// and fall back to the original intrinsic of `GetFunctionRealm(newTarget)`,
    /// not to a potentially replaced global constructor binding.
    pub(in crate::runtime) fn get_constructor_prototype(
        &mut self,
        dom: &mut Dom,
        target: ObjectId,
        intrinsic: impl FnOnce(&RealmRecord) -> ObjectId,
    ) -> Result<ObjectId, JsError> {
        if let JsValue::Object(prototype) = self.get_member(dom, target, "prototype")? {
            return Ok(prototype);
        }
        let realm = self.function_realm(target)?;
        Ok(intrinsic(self.realm.record(realm)))
    }

    pub(in crate::runtime) fn new_target_intrinsic_prototype(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        intrinsic: impl FnOnce(&RealmRecord) -> ObjectId,
    ) -> Result<ObjectId, JsError> {
        let target = match self.new_target_stack.last() {
            Some(JsValue::Object(target)) => *target,
            _ => constructor,
        };
        self.get_constructor_prototype(dom, target, intrinsic)
    }

    /// ECMA-262 10.2.2: restore the caller's execution context before checking
    /// a normal derived constructor result. Errors raised within the body stay
    /// in the constructor's realm; errors from these final checks belong to the
    /// caller's original intrinsics.
    fn finish_derived_constructor(
        &mut self,
        result: Result<JsValue, JsError>,
        caller_realm: crate::RealmId,
    ) -> Result<JsValue, JsError> {
        let error = match result? {
            JsValue::Object(instance) => return Ok(JsValue::Object(instance)),
            JsValue::Undefined => JsError::reference(
                "Must call super constructor in derived class before accessing 'this' or returning from derived constructor",
            ),
            _ => JsError::type_error("derived constructor did not return an object"),
        };
        if caller_realm == self.realm.current_realm() {
            return Err(error);
        }
        self.with_realm(caller_realm, |runtime| {
            runtime.thrown_in_current_realm(Err(error))
        })
    }

    fn construct_dispatch(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
        caller_realm: crate::RealmId,
    ) -> Result<JsValue, JsError> {
        // `new.target` supplies the instance prototype: a `super()` call from
        // a derived constructor must create an object whose prototype is the
        // derived class's prototype, not the parent's.
        let new_target = self
            .new_target_stack
            .last()
            .cloned()
            .unwrap_or(JsValue::Object(constructor));
        let target = match &new_target {
            JsValue::Object(target) => *target,
            _ => constructor,
        };
        match self.realm.host(constructor) {
            Some(ObjectHost::SymbolConstructor) => {
                Err(JsError::type_error("Symbol is not a constructor"))
            }
            Some(ObjectHost::ObjectConstructor) => {
                // Object called with a distinct NewTarget creates a fresh
                // object, ignoring the argument, even when it is an object.
                if target == constructor {
                    self.object_constructor(arguments)
                } else {
                    let prototype = self.get_constructor_prototype(
                        dom,
                        target,
                        RealmRecord::ordinary_object_prototype,
                    )?;
                    self.with_transient_roots(&[prototype], |runtime| {
                        runtime.ensure_heap_capacity(1)?;
                        Ok(JsValue::Object(
                            runtime.realm.create_object(Some(prototype)),
                        ))
                    })
                }
            }
            Some(ObjectHost::ArrayConstructor) => {
                let prototype = self.get_constructor_prototype(
                    dom,
                    target,
                    RealmRecord::array_intrinsic_prototype,
                )?;
                self.with_transient_roots(&[prototype], |runtime| {
                    let JsValue::Object(array) = runtime.array_constructor(arguments)? else {
                        unreachable!("Array constructor returns an object")
                    };
                    let applied = runtime.realm.set_prototype(array, Some(prototype));
                    debug_assert!(applied);
                    Ok(JsValue::Object(array))
                })
            }
            Some(ObjectHost::StringConstructor) => {
                let text = match arguments.first() {
                    None => JsString::from(String::new()),
                    Some(value) => self.to_string_value(dom, value)?,
                };
                let prototype =
                    self.get_constructor_prototype(dom, target, RealmRecord::string_prototype)?;
                self.with_transient_roots(&[prototype], |runtime| {
                    runtime.ensure_heap_capacity(1)?;
                    Ok(JsValue::Object(
                        runtime.realm.string_wrapper_with_prototype(text, prototype),
                    ))
                })
            }
            // ECMA-262 21.1.1.1: an absent value is +0, while an explicit
            // `undefined` converts to NaN; the prototype comes from new.target.
            Some(ObjectHost::NumberConstructor) => {
                let number = match arguments.first() {
                    None => 0.0,
                    Some(value) => self.number_conversion(dom, value)?,
                };
                let prototype = self.get_constructor_prototype(
                    dom,
                    target,
                    RealmRecord::number_primitive_prototype,
                )?;
                self.with_transient_roots(&[prototype], |runtime| {
                    runtime.ensure_heap_capacity(1)?;
                    Ok(JsValue::Object(
                        runtime
                            .realm
                            .number_primitive_wrapper(number, Some(prototype)),
                    ))
                })
            }
            Some(ObjectHost::BooleanConstructor) => {
                // ECMA-262 20.3.1.1: an absent value is `undefined`, which is falsy.
                let value = arguments.first().is_some_and(JsValue::is_truthy);
                let prototype = self.get_constructor_prototype(
                    dom,
                    target,
                    RealmRecord::boolean_primitive_prototype,
                )?;
                self.with_transient_roots(&[prototype], |runtime| {
                    runtime.ensure_heap_capacity(1)?;
                    Ok(JsValue::Object(
                        runtime
                            .realm
                            .boolean_wrapper_with_prototype(value, prototype),
                    ))
                })
            }
            Some(ObjectHost::FunctionConstructor(kind)) => {
                // CreateDynamicFunction parses the argument strings before the
                // observable lookup on NewTarget. Its freshly allocated function
                // must inherit from the actual NewTarget's intrinsic prototype.
                let value = self.function_constructor(dom, arguments, kind)?;
                let JsValue::Object(function) = value else {
                    unreachable!("Function constructor returns an object")
                };
                self.with_transient_roots(&[function], |runtime| {
                    let prototype = runtime.get_constructor_prototype(dom, target, |realm| {
                        realm.dynamic_function_intrinsic_prototype(kind)
                    })?;
                    let applied = runtime.realm.set_prototype(function, Some(prototype));
                    debug_assert!(applied);
                    Ok(JsValue::Object(function))
                })
            }
            // OrdinaryCreateFromConstructor(NewTarget, %Date.prototype%): after the
            // value is converted, the prototype comes from new.target.
            Some(ObjectHost::DateConstructor) => {
                let ms = self.date_from_constructor_arguments(dom, arguments)?;
                let prototype = self.get_constructor_prototype(
                    dom,
                    target,
                    RealmRecord::date_intrinsic_prototype,
                )?;
                self.with_transient_roots(&[prototype], |runtime| {
                    runtime.ensure_heap_capacity(1)?;
                    Ok(JsValue::Object(
                        runtime.realm.date_wrapper(ms, Some(prototype)),
                    ))
                })
            }
            Some(ObjectHost::ErrorConstructor(kind)) => {
                self.error_constructor(dom, constructor, &new_target, kind, arguments)
            }
            Some(ObjectHost::DomExceptionConstructor) => {
                self.dom_exception_constructor(constructor, arguments)
            }
            // Like every `Error` subclass, `AggregateError` needs `new`.
            Some(ObjectHost::AggregateErrorConstructor) => {
                self.aggregate_error_constructor(dom, constructor, &new_target, arguments)
            }
            // `new.target` supplies the prototype; `SuppressedError` also works without `new`.
            Some(ObjectHost::SuppressedErrorConstructor) => {
                self.suppressed_error_constructor(dom, &new_target, arguments)
            }
            Some(ObjectHost::DisposableStackConstructor(kind)) => {
                self.disposable_stack_constructor(dom, &new_target, kind)
            }
            Some(ObjectHost::TemporalConstructor(kind)) => {
                self.temporal_construct(dom, kind, &new_target, arguments)
            }
            Some(ObjectHost::IntlConstructor(kind)) => {
                self.intl_construct(dom, kind, constructor, Some(&new_target), arguments)
            }
            Some(ObjectHost::PromiseConstructor) => self.construct_promise(dom, target, arguments),
            Some(ObjectHost::Canvas(
                crate::runtime::builtins::canvas::CanvasObject::Constructor(kind),
            )) => self.canvas_construct(dom, kind, arguments),
            Some(ObjectHost::EventConstructor) => {
                self.event_constructor(dom, constructor, target, arguments)
            }
            Some(ObjectHost::DomNodeConstructor(kind)) => {
                self.construct_dom_node(dom, kind, arguments)
            }
            Some(ObjectHost::DomParserConstructor) => self.construct_dom_parser(dom, &new_target),
            Some(ObjectHost::RangeConstructor) => self.range_constructor(dom),
            Some(ObjectHost::StaticRangeConstructor) => {
                self.static_range_constructor(dom, arguments)
            }
            Some(ObjectHost::DomConstructor) => Err(JsError::type_error("Illegal constructor")),
            Some(ObjectHost::CssStyleSheetConstructor) => {
                self.construct_style_sheet(dom, constructor)
            }
            Some(ObjectHost::ImageConstructor) => self.image_constructor(dom, arguments),
            Some(ObjectHost::MediaSourceConstructor) => self.media_source_constructor(constructor),
            Some(ObjectHost::VideoConstructor) => {
                self.video_constructor(dom, constructor, arguments)
            }
            Some(ObjectHost::AudioConstructor) => {
                self.audio_constructor(dom, constructor, arguments)
            }
            Some(ObjectHost::XmlHttpRequestConstructor) => {
                self.xml_http_request_constructor(constructor)
            }
            Some(ObjectHost::AbortControllerConstructor) => {
                self.abort_controller_constructor(constructor)
            }
            Some(ObjectHost::FormDataConstructor) => self.form_data_constructor(constructor),
            Some(ObjectHost::TextEncoderConstructor) => self.text_encoder_constructor(constructor),
            Some(ObjectHost::TextDecoderConstructor) => {
                self.text_decoder_constructor(constructor, arguments)
            }
            Some(ObjectHost::DataViewConstructor) => {
                self.data_view_constructor(dom, constructor, arguments)
            }
            Some(ObjectHost::ArrayBufferConstructor) => {
                self.array_buffer_constructor(dom, constructor, arguments, false)
            }
            Some(ObjectHost::SharedArrayBufferConstructor) => {
                self.array_buffer_constructor(dom, constructor, arguments, true)
            }
            Some(ObjectHost::ResponseConstructor) => {
                self.response_constructor(constructor, arguments)
            }
            Some(ObjectHost::BlobConstructor) => self.blob_constructor(dom, constructor, arguments),
            Some(ObjectHost::WorkerConstructor) => {
                self.worker_constructor(dom, constructor, arguments)
            }
            Some(ObjectHost::ShadowRealmConstructor) => {
                self.shadow_realm_construct(dom, &new_target)
            }
            Some(ObjectHost::ProxyConstructor) => self.proxy_constructor(constructor, arguments),
            Some(ObjectHost::IntersectionObserverConstructor) => {
                self.intersection_observer_constructor(dom, constructor, arguments)
            }
            Some(ObjectHost::MutationObserverConstructor) => {
                self.mutation_observer_constructor(constructor, arguments)
            }
            Some(ObjectHost::ResizeObserverConstructor) => {
                self.resize_observer_constructor(constructor, arguments)
            }
            Some(ObjectHost::FinalizationRegistryConstructor) => {
                self.finalization_registry_construct(dom, constructor, arguments)
            }
            Some(ObjectHost::WeakRefConstructor) => {
                self.weak_ref_construct(dom, constructor, arguments)
            }
            Some(ObjectHost::CollectionConstructor(kind)) => {
                self.collection_constructor(dom, constructor, kind, arguments)
            }
            Some(ObjectHost::TypedArrayConstructor(kind)) => {
                self.typed_array_constructor(dom, constructor, kind, arguments)
            }
            Some(ObjectHost::RegExpConstructor) => {
                self.regexp_constructor_value(dom, constructor, arguments, false)
            }
            Some(ObjectHost::UrlConstructor) => self.url_constructor(dom, constructor, arguments),
            Some(ObjectHost::UrlSearchParamsConstructor) => {
                self.url_search_params_constructor(dom, constructor, arguments)
            }
            Some(ObjectHost::ArrowFunction(_)) => {
                Err(JsError::type_error("arrow function is not a constructor"))
            }
            Some(ObjectHost::NativeFunction(NativeFunction::IteratorConstructor)) => {
                // `new Iterator()` directly is abstract, but `super()` from a
                // subclass constructs an ordinary object with the subclass's
                // prototype, exactly like the spec's NewTarget check. The
                // nested-`new` scope push means a direct `new Iterator()`
                // always resolves new.target to Iterator itself.
                let new_target = self
                    .new_target_stack
                    .last()
                    .cloned()
                    .unwrap_or(JsValue::Object(constructor));
                if new_target == JsValue::Object(constructor) {
                    return Err(JsError::type_error("Iterator is abstract"));
                }
                let prototype = self.get_constructor_prototype(
                    dom,
                    target,
                    RealmRecord::iterator_intrinsic_prototype,
                )?;
                self.with_transient_roots(&[prototype], |runtime| {
                    runtime.ensure_heap_capacity(1)?;
                    Ok(JsValue::Object(
                        runtime.realm.create_object(Some(prototype)),
                    ))
                })
            }
            Some(ObjectHost::UserFunction(index))
                if self
                    .functions
                    .get(index)
                    .is_some_and(|function| function.kind != FunctionKind::Normal) =>
            {
                Err(JsError::type_error(
                    "generator or async function is not a constructor",
                ))
            }
            Some(ObjectHost::UserFunction(index)) => {
                let class = self
                    .functions
                    .get(index)
                    .and_then(|function| function.class.clone());
                match class {
                    Some(class) if !class.constructor => {
                        Err(JsError::type_error("class method is not a constructor"))
                    }
                    Some(class) => {
                        if class.default_derived {
                            // ECMA-262 15.7.14 default derived [[Construct]]:
                            // the original ArgumentsList is forwarded as is,
                            // without materializing or iterating an Array.
                            let parent = self
                                .realm
                                .get_prototype(constructor)
                                .filter(|parent| self.is_constructor(*parent))
                                .ok_or_else(|| JsError::type_error("super is not a constructor"))?;
                            let value =
                                self.construct_with_target(dom, parent, arguments, new_target)?;
                            let JsValue::Object(instance) = value else {
                                return Err(JsError::type_error(
                                    "super constructor returned a non-object",
                                ));
                            };
                            self.with_transient_roots(&[instance], |runtime| {
                                runtime.run_instance_fields(dom, &class, instance)?;
                                Ok(JsValue::Object(instance))
                            })
                        } else if class.derived {
                            // A derived constructor receives `this` from its
                            // `super()` call; call_user returns the final
                            // `this` on normal completion.
                            let result = self.invoke_user_body(
                                dom,
                                constructor,
                                index,
                                arguments,
                                JsValue::Undefined,
                                true,
                            );
                            self.finish_derived_constructor(result, caller_realm)
                        } else {
                            self.ensure_heap_capacity(1)?;
                            let prototype = Some(self.get_constructor_prototype(
                                dom,
                                target,
                                RealmRecord::ordinary_object_prototype,
                            )?);
                            let instance = self.realm.create_object(prototype);
                            self.with_transient_roots(&[instance], |runtime| {
                                runtime.run_instance_fields(dom, &class, instance)?;
                                let result = runtime.invoke_user_body(
                                    dom,
                                    constructor,
                                    index,
                                    arguments,
                                    JsValue::Object(instance),
                                    true,
                                )?;
                                if matches!(result, JsValue::Object(_)) {
                                    Ok(result)
                                } else {
                                    Ok(JsValue::Object(instance))
                                }
                            })
                        }
                    }
                    None => {
                        self.ensure_heap_capacity(1)?;
                        let prototype = Some(self.get_constructor_prototype(
                            dom,
                            target,
                            RealmRecord::ordinary_object_prototype,
                        )?);
                        let instance = self.realm.create_object(prototype);
                        self.with_transient_roots(&[instance], |runtime| {
                            let result = runtime.invoke_user_body(
                                dom,
                                constructor,
                                index,
                                arguments,
                                JsValue::Object(instance),
                                true,
                            )?;
                            if matches!(result, JsValue::Object(_)) {
                                Ok(result)
                            } else {
                                Ok(JsValue::Object(instance))
                            }
                        })
                    }
                }
            }
            Some(ObjectHost::BoundCallable { .. }) => {
                self.construct_bound_callable(dom, constructor, arguments)
            }
            Some(ObjectHost::Proxy { .. }) => {
                self.proxy_construct(dom, constructor, arguments, new_target.clone())
            }
            _ => Err(JsError::type_error("value is not a constructor")),
        }
    }

    /// ECMA-262 10.2.5.4 `BoundFunctionCreate` + `[[Construct]]`: a bound
    /// function forwards construction to its target with the bound receiver and
    /// the bound arguments prepended, and the wrapper itself supplies the
    /// `new.target` the target observes.
    fn construct_bound_callable(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::BoundCallable {
            target,
            arguments: bound_arguments,
            ..
        }) = self.realm.host(constructor)
        else {
            return Err(JsError::type_error("value is not a constructor"));
        };
        if !self.is_constructor(target) {
            return Err(JsError::type_error("value is not a constructor"));
        }
        let mut combined = bound_arguments;
        combined.extend_from_slice(arguments);
        // §10.2.5.4: the wrapper is only transparent to `new.target` when it is
        // itself the new target, as in `new (C.bind(null, 8))()`. An explicit
        // `Reflect.construct(B, args, Other)` keeps `Other`.
        let new_target = self
            .new_target_stack
            .last()
            .filter(|value| **value != JsValue::Object(constructor))
            .cloned()
            .unwrap_or(JsValue::Object(target));
        self.construct_with_target(dom, target, &combined, new_target)
    }

    pub(super) fn call(
        &mut self,
        dom: &mut Dom,
        callee: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        self.call_with_this(dom, callee, arguments, JsValue::Undefined)
    }

    /// [[Call]] of `callee` with `receiver` as `this`. The call runs in the
    /// callee's realm: its [[Realm]] becomes the realm of the running execution
    /// context (ECMA-262 9.3.3 and 9.4). An error that leaves that realm is
    /// materialized there, as an exception of the realm that raised it.
    pub(super) fn call_with_this(
        &mut self,
        dom: &mut Dom,
        callee: ObjectId,
        arguments: &[JsValue],
        receiver: JsValue,
    ) -> Result<JsValue, JsError> {
        // The transient primitive receiver belongs only to the currently
        // executing native. A nested explicit wrapper or user callback must
        // never see that outer receiver as its own this value.
        let previous_primitive = self.primitive_receiver.take();
        let target_realm = self.call_execution_realm(callee);
        // The realm the call is made from. A native that acts for its caller, such
        // as `postMessage`, reads it from `caller_realms`, because the callee's
        // realm is current while it runs.
        let caller_realm = self.realm.current_realm();
        self.caller_realms.push(caller_realm);
        let result = if target_realm == caller_realm {
            self.call_in_current_realm(dom, callee, arguments, receiver)
        } else {
            let previous_realm = self.realm.enter_realm(target_realm);
            let result = self.call_in_current_realm(dom, callee, arguments, receiver);
            let result = self.thrown_in_current_realm(result);
            self.realm.enter_realm(previous_realm);
            result
        };
        self.caller_realms.pop();
        self.primitive_receiver = previous_primitive;
        result
    }

    /// Turns an error that is about to leave the current realm into the
    /// realm's own thrown value (a standard error is created in this realm), so
    /// the caller sees the exception the callee's realm raised.
    fn thrown_in_current_realm(
        &mut self,
        result: Result<JsValue, JsError>,
    ) -> Result<JsValue, JsError> {
        match result {
            Err(error)
                if error.thrown_value().is_none()
                    && !matches!(error.kind(), JsErrorKind::Throw) =>
            {
                let value = self.error_to_thrown_value(&error)?;
                Err(JsError::thrown_with_message(value, error.message()))
            }
            other => other,
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "call dispatch covers all callable host variants"
    )]
    fn call_in_current_realm(
        &mut self,
        dom: &mut Dom,
        callee: ObjectId,
        arguments: &[JsValue],
        receiver: JsValue,
    ) -> Result<JsValue, JsError> {
        // Every call path (interpreter, native builtin, microtask, timer)
        // reaches here. The callee, receiver and arguments are reachable only
        // from this Rust frame, so pin them while user code runs and can
        // collect: a fresh function expression or a promise handler must not
        // be swept mid-call.
        let roots = self.transient_roots.len();
        self.transient_roots.push(callee);
        for argument in arguments {
            if let JsValue::Object(object) = argument {
                self.transient_roots.push(*object);
            }
        }
        if let JsValue::Object(object) = &receiver {
            self.transient_roots.push(*object);
        }
        let result = self.call_in_current_realm_pinned(dom, callee, arguments, receiver);
        self.transient_roots.truncate(roots);
        result
    }

    fn call_in_current_realm_pinned(
        &mut self,
        dom: &mut Dom,
        callee: ObjectId,
        arguments: &[JsValue],
        receiver: JsValue,
    ) -> Result<JsValue, JsError> {
        self.consume_step()?;
        self.check_call_depth()?;
        self.calls_active = self.calls_active.saturating_add(1);
        // Ordinary function calls are the overwhelming majority. Reading the
        // host discriminant in place avoids cloning the whole ObjectHost enum
        // just to dispatch; only user code runs inside call_user.
        let user_function = match self.realm.host_ref(callee) {
            Some(ObjectHost::UserFunction(index)) => Some((*index, true)),
            Some(ObjectHost::ArrowFunction(index)) => Some((*index, false)),
            _ => None,
        };
        let result = if let Some((index, create_arguments)) = user_function {
            if create_arguments
                && self
                    .functions
                    .get(index)
                    .and_then(|function| function.class.as_ref())
                    .is_some_and(|class| class.constructor)
            {
                Err(JsError::type_error(
                    "class constructor cannot be invoked without 'new'",
                ))
            } else {
                self.call_user(dom, callee, index, arguments, receiver, create_arguments)
            }
        } else if callee.is_html_dda() {
            self.all_collection_item(dom, callee, arguments)
        } else {
            match self.realm.host(callee) {
                Some(ObjectHost::ObjectConstructor) => self.object_constructor(arguments),
                Some(ObjectHost::ArrayConstructor) => self.array_constructor(arguments),
                Some(ObjectHost::FunctionConstructor(kind)) => {
                    self.function_constructor(dom, arguments, kind)
                }
                // ECMA-262 22.1.1.1 step 2.a: `String(symbol)` without `new` is the
                // symbol's descriptive string, not a ToString (which would throw).
                Some(ObjectHost::StringConstructor) => {
                    Ok(JsValue::String(match arguments.first() {
                        None => (String::new()).into(),
                        Some(JsValue::Symbol(symbol)) => symbol.to_display(),
                        Some(value) => self.to_string_value(dom, value)?,
                    }))
                }
                Some(ObjectHost::NumberConstructor) => {
                    Ok(JsValue::Number(match arguments.first() {
                        None => 0.0,
                        Some(value) => self.number_conversion(dom, value)?,
                    }))
                }
                Some(ObjectHost::BigIntConstructor) => self.bigint_function(dom, arguments),
                Some(ObjectHost::BooleanConstructor) => Ok(JsValue::Boolean(
                    arguments.first().is_some_and(JsValue::is_truthy),
                )),
                // `Date()` called as a function yields the current time string.
                Some(ObjectHost::DateConstructor) => Ok(JsValue::String(
                    (Self::format_date_utc(Self::now_ms())).into(),
                )),
                Some(ObjectHost::SymbolInstance(_)) => {
                    Err(JsError::type_error("Symbol wrapper is not callable"))
                }
                // `Symbol(desc)` creates a unique primitive symbol.
                Some(ObjectHost::SymbolConstructor) => {
                    let description = match arguments.first() {
                        None | Some(JsValue::Undefined) => None,
                        Some(value) => Some(self.to_string_value(dom, value)?),
                    };
                    Ok(JsValue::Symbol(self.create_symbol(description)))
                }
                Some(ObjectHost::EventConstructor) => {
                    Err(JsError::type_error("Event constructor requires 'new'"))
                }
                Some(ObjectHost::Canvas(
                    crate::runtime::builtins::canvas::CanvasObject::Constructor(_),
                )) => Err(JsError::type_error("Constructor requires 'new'")),
                Some(ObjectHost::DomConstructor) => Err(JsError::type_error("Illegal constructor")),
                Some(ObjectHost::CssStyleSheetConstructor) => Err(JsError::type_error(
                    "CSSStyleSheet constructor requires 'new'",
                )),
                Some(ObjectHost::DomNodeConstructor(_)) => Err(JsError::type_error(
                    "Failed to construct a DOM node: please use the 'new' operator",
                )),
                Some(ObjectHost::DomParserConstructor) => {
                    Err(JsError::type_error("DOMParser constructor requires 'new'"))
                }
                Some(ObjectHost::RangeConstructor | ObjectHost::StaticRangeConstructor) => {
                    Err(JsError::type_error(
                        "Failed to construct a Range: please use the 'new' operator",
                    ))
                }
                Some(ObjectHost::ImageConstructor) => self.image_constructor(dom, arguments),
                Some(ObjectHost::MediaSourceConstructor) => Err(JsError::type_error(
                    "MediaSource constructor requires 'new'",
                )),
                // Legacy web compatibility: `Video()`/`Audio()` without `new`
                // construct, exactly like `Image()`.
                Some(ObjectHost::VideoConstructor) => {
                    self.video_constructor(dom, callee, arguments)
                }
                Some(ObjectHost::AudioConstructor) => {
                    self.audio_constructor(dom, callee, arguments)
                }
                Some(ObjectHost::XmlHttpRequestConstructor) => Err(JsError::type_error(
                    "XMLHttpRequest constructor requires 'new'",
                )),
                Some(ObjectHost::AbortControllerConstructor) => Err(JsError::type_error(
                    "AbortController constructor requires 'new'",
                )),
                Some(ObjectHost::FormDataConstructor) => {
                    Err(JsError::type_error("FormData constructor requires 'new'"))
                }
                // §25.2.5 `DataView`, §10.2.4 `TextEncoder` and
                // §10.2.4.1 `TextDecoder` are all `new`-only.
                Some(ObjectHost::TextEncoderConstructor) => Err(JsError::type_error(
                    "TextEncoder constructor requires 'new'",
                )),
                Some(ObjectHost::TextDecoderConstructor) => Err(JsError::type_error(
                    "TextDecoder constructor requires 'new'",
                )),
                Some(ObjectHost::DataViewConstructor) => {
                    Err(JsError::type_error("DataView constructor requires 'new'"))
                }
                Some(ObjectHost::ArrayBufferConstructor) => Err(JsError::type_error(
                    "ArrayBuffer constructor requires 'new'",
                )),
                Some(ObjectHost::SharedArrayBufferConstructor) => Err(JsError::type_error(
                    "SharedArrayBuffer constructor requires 'new'",
                )),
                Some(ObjectHost::ResponseConstructor) => {
                    Err(JsError::type_error("Response constructor requires 'new'"))
                }
                Some(ObjectHost::BlobConstructor) => self.blob_constructor(dom, callee, arguments),
                Some(ObjectHost::WorkerConstructor) => {
                    Err(JsError::type_error("Worker constructor requires 'new'"))
                }
                Some(ObjectHost::ProxyConstructor) => {
                    Err(JsError::type_error("Proxy constructor requires 'new'"))
                }
                Some(ObjectHost::IntersectionObserverConstructor) => Err(JsError::type_error(
                    "IntersectionObserver constructor requires 'new'",
                )),
                Some(ObjectHost::MutationObserverConstructor) => Err(JsError::type_error(
                    "MutationObserver constructor requires 'new'",
                )),
                Some(ObjectHost::ResizeObserverConstructor) => Err(JsError::type_error(
                    "ResizeObserver constructor requires 'new'",
                )),
                Some(ObjectHost::FinalizationRegistryConstructor) => {
                    Err(JsError::type_error("FinalizationRegistry requires 'new'"))
                }
                Some(ObjectHost::WeakRefConstructor) => {
                    Err(JsError::type_error("WeakRef requires 'new'"))
                }
                Some(ObjectHost::CollectionConstructor(_)) => {
                    Err(JsError::type_error("collection constructors require 'new'"))
                }
                Some(ObjectHost::TypedArrayConstructor(_)) => Err(JsError::type_error(
                    "typed array constructors require 'new'",
                )),
                Some(ObjectHost::RegExpConstructor) => {
                    // `RegExp(re)` called without `new` behaves like construction,
                    // except that a same-realm pattern is returned unchanged.
                    self.regexp_constructor_value(dom, callee, arguments, true)
                }
                Some(ObjectHost::UrlConstructor) => self.url_constructor(dom, callee, arguments),
                Some(ObjectHost::UrlSearchParamsConstructor) => {
                    self.url_search_params_constructor(dom, callee, arguments)
                }
                Some(ObjectHost::ErrorConstructor(kind)) => {
                    self.error_constructor(dom, callee, &JsValue::Undefined, kind, arguments)
                }
                // AggregateError (ECMA-262 20.5.7.1) may be called without `new`;
                // its NewTarget is then the active function.
                Some(ObjectHost::AggregateErrorConstructor) => {
                    self.aggregate_error_constructor(dom, callee, &JsValue::Undefined, arguments)
                }
                Some(ObjectHost::SuppressedErrorConstructor) => {
                    self.suppressed_error_constructor(dom, &JsValue::Object(callee), arguments)
                }
                Some(ObjectHost::DisposableStackConstructor(kind)) => {
                    Err(JsError::type_error(if kind.is_async() {
                        "AsyncDisposableStack constructor requires 'new'"
                    } else {
                        "DisposableStack constructor requires 'new'"
                    }))
                }
                Some(ObjectHost::TemporalConstructor(_)) => {
                    Err(JsError::type_error("Temporal constructors require 'new'"))
                }
                Some(ObjectHost::IntlConstructor(
                    crate::runtime::builtins::intl::IntlKind::Segmenter
                    | crate::runtime::builtins::intl::IntlKind::Locale
                    | crate::runtime::builtins::intl::IntlKind::ListFormat
                    | crate::runtime::builtins::intl::IntlKind::DisplayNames
                    | crate::runtime::builtins::intl::IntlKind::PluralRules
                    | crate::runtime::builtins::intl::IntlKind::DurationFormat,
                )) => Err(JsError::type_error("Intl constructor requires 'new'")),
                Some(ObjectHost::IntlConstructor(
                    crate::runtime::builtins::intl::IntlKind::RelativeTimeFormat,
                )) => Err(JsError::type_error(
                    "Intl.RelativeTimeFormat constructor requires 'new'",
                )),
                Some(ObjectHost::IntlConstructor(kind)) => {
                    self.intl_call(dom, kind, callee, &receiver, arguments)
                }
                Some(ObjectHost::DisposeAwaitResume { stack, rejected }) => {
                    let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    self.resume_async_disposal(dom, stack, rejected, value)
                }
                // WebIDL §4.4's interface object has a constructor operation, so
                // `DOMException("m", "NotFoundError")` without `new` constructs one
                // exactly as `new DOMException("m", "NotFoundError")` does.
                Some(ObjectHost::DomExceptionConstructor) => {
                    self.dom_exception_constructor(callee, arguments)
                }
                Some(ObjectHost::NativeFunction(
                    function @ (NativeFunction::ObjectPrototypeHasOwnProperty
                    | NativeFunction::ObjectProtoGetter
                    | NativeFunction::ObjectProtoSetter
                    | NativeFunction::ObjectDefineGetter
                    | NativeFunction::ObjectDefineSetter
                    | NativeFunction::ObjectLookupGetter
                    | NativeFunction::ObjectLookupSetter
                    | NativeFunction::ObjectPrototypeToLocaleString),
                )) => self.object_method_receiver(dom, function, &receiver, arguments),
                Some(ObjectHost::NativeFunction(NativeFunction::ObjectPrototypeToString)) => {
                    // `toString.call(primitive)` never materializes an object.
                    Ok(JsValue::String(JsString::from(
                        self.object_to_string_tag(dom, &receiver)?,
                    )))
                }
                // §20.1.3.7 `Object.prototype.valueOf` is `ToObject(this)`: a
                // primitive yields its wrapper, and a nullish receiver throws.
                Some(ObjectHost::NativeFunction(NativeFunction::ObjectPrototypeValueOf)) => {
                    Ok(JsValue::Object(self.to_object(&receiver)?))
                }
                // ECMA-262 22.2.6.17 `RegExp.prototype.toString` step 2: a `this` that is
                // not an Object is a `TypeError`, so a primitive or undefined receiver never
                // reaches a wrapper or the global object.
                Some(ObjectHost::NativeFunction(NativeFunction::RegExpToString)) => {
                    match receiver {
                        JsValue::Object(object) => {
                            self.call_native(dom, NativeFunction::RegExpToString, object, arguments)
                        }
                        _ => Err(JsError::type_error(
                            "RegExp.prototype.toString requires an object receiver",
                        )),
                    }
                }
                // ECMA-262 21.4.4.45 `Date.prototype[@@toPrimitive]` reads `this` as an
                // Object, so a primitive receiver is a `TypeError`, not a wrapper.
                Some(ObjectHost::NativeFunction(NativeFunction::DateSymbolToPrimitive)) => {
                    match receiver {
                        JsValue::Object(object) => self.call_native(
                            dom,
                            NativeFunction::DateSymbolToPrimitive,
                            object,
                            arguments,
                        ),
                        _ => Err(JsError::type_error(
                            "Date.prototype[Symbol.toPrimitive] called on a non-object",
                        )),
                    }
                }
                Some(ObjectHost::NativeFunction(NativeFunction::FunctionPrototype)) => {
                    Ok(JsValue::Undefined)
                }
                // ECMA-262 20.2.3.5: a function written in source answers the text it
                // was parsed from. A built-in or bound function answers the
                // implementation-defined NativeFunction form, whose name must be a
                // PropertyName, so a name that is not one is left out.
                Some(ObjectHost::NativeFunction(NativeFunction::FunctionToString)) => {
                    let function = Self::require_callable_object(&receiver, &self.realm)?;
                    let source = match self.realm.host(function) {
                        Some(
                            ObjectHost::UserFunction(index) | ObjectHost::ArrowFunction(index),
                        ) => self
                            .functions
                            .get(index)
                            .and_then(|function| function.source.clone()),
                        _ => None,
                    };
                    if let Some(source) = source {
                        return Ok(JsValue::String(source.as_js_string()));
                    }
                    let name = self
                        .realm
                        .get_property(function, "name")
                        .map_or_else(String::new, |value| (value.to_js_string()).to_lossy());
                    let is_identifier = |text: &str| {
                        let mut characters = text.chars();
                        characters.next().is_some_and(|first| {
                            first == '_' || first == '$' || first.is_alphabetic()
                        }) && characters.all(|character| {
                            character == '_' || character == '$' || character.is_alphanumeric()
                        })
                    };
                    let is_computed = |text: &str| text.starts_with('[') && text.ends_with(']');
                    let accessor = name
                        .strip_prefix("get ")
                        .or_else(|| name.strip_prefix("set "));
                    let named = is_identifier(&name)
                        || is_computed(&name)
                        || accessor.is_some_and(|rest| is_identifier(rest) || is_computed(rest));
                    let native_name = if named { name } else { String::new() };
                    Ok(JsValue::String(
                        (format!("function {native_name}() {{ [native code] }}")).into(),
                    ))
                }
                // §20.2.3.6 `Function.prototype[@@hasInstance](V)`: `this` is `C`.
                Some(ObjectHost::NativeFunction(NativeFunction::FunctionHasInstance)) => {
                    let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    Ok(JsValue::Boolean(
                        self.ordinary_has_instance(dom, &receiver, &value)?,
                    ))
                }
                Some(ObjectHost::ShadowRealmConstructor) => Err(JsError::type_error(
                    "ShadowRealm constructor requires 'new'",
                )),
                Some(ObjectHost::NativeFunction(NativeFunction::ShadowRealmEvaluate)) => {
                    self.shadow_realm_evaluate(dom, &receiver, arguments)
                }
                Some(ObjectHost::NativeFunction(NativeFunction::ShadowRealmImportValue)) => {
                    self.shadow_realm_import_value(dom, &receiver, arguments)
                }
                Some(ObjectHost::WrappedFunction(target)) => {
                    self.call_wrapped_function(dom, target, arguments, receiver)
                }
                Some(ObjectHost::NativeFunction(NativeFunction::FunctionCall)) => {
                    self.function_call(dom, &receiver, arguments)
                }
                Some(ObjectHost::NativeFunction(NativeFunction::FunctionApply)) => {
                    // apply(thisArg, [args...])
                    let callable = Self::require_callable_object(&receiver, &self.realm)?;
                    let this_argument = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    // §20.2.3.1 step 3: `CreateListFromArrayLike`, which throws for a
                    // primitive argArray; `null` and `undefined` mean no arguments.
                    let call_arguments = match arguments.get(1) {
                        None | Some(JsValue::Undefined | JsValue::Null) => Vec::new(),
                        Some(list) => self.create_list_from_array_like(dom, list)?,
                    };
                    self.call_with_this(dom, callable, &call_arguments, this_argument)
                }
                Some(ObjectHost::NativeFunction(NativeFunction::FunctionBind)) => {
                    self.function_bind(dom, &receiver, arguments)
                }
                Some(ObjectHost::NativeFunction(NativeFunction::UrlToString)) => {
                    Ok(self.url_to_string(&receiver))
                }
                Some(ObjectHost::NativeFunction(
                    function @ (NativeFunction::UrlSearchParamsGet
                    | NativeFunction::UrlSearchParamsGetAll
                    | NativeFunction::UrlSearchParamsHas
                    | NativeFunction::UrlSearchParamsSet
                    | NativeFunction::UrlSearchParamsAppend
                    | NativeFunction::UrlSearchParamsDelete
                    | NativeFunction::UrlSearchParamsSort
                    | NativeFunction::UrlSearchParamsToString
                    | NativeFunction::UrlSearchParamsForEach
                    | NativeFunction::UrlSearchParamsKeys
                    | NativeFunction::UrlSearchParamsValues
                    | NativeFunction::UrlSearchParamsEntries
                    | NativeFunction::UrlSearchParamsSize),
                )) => self.url_search_params_method(&receiver, function, arguments, dom),
                // §20.1.3.3 `isPrototypeOf` returns false for a primitive V before
                // ToObject(this), so only an object V reaches a nullish receiver's TypeError.
                Some(ObjectHost::NativeFunction(NativeFunction::ObjectPrototypeIsPrototypeOf))
                    if matches!(receiver, JsValue::Null | JsValue::Undefined)
                        && matches!(arguments.first(), Some(JsValue::Object(_))) =>
                {
                    Err(JsError::type_error(
                        "Object.prototype.isPrototypeOf called on null or undefined",
                    ))
                }
                // A built-in whose receiver is `RequireObjectCoercible`d gets the
                // nullish `this` as a `TypeError`, not the global object.
                Some(ObjectHost::NativeFunction(function))
                    if matches!(receiver, JsValue::Null | JsValue::Undefined)
                        && function.requires_coercible_this() =>
                {
                    Err(JsError::type_error(format!(
                        "{function:?} called on null or undefined"
                    )))
                }
                // ECMA-262 22.2.6 accessors require an Object `this`; a primitive is a TypeError.
                Some(ObjectHost::NativeFunction(NativeFunction::RegExpAccessor(_)))
                    if !matches!(receiver, JsValue::Object(_)) =>
                {
                    Err(JsError::type_error(
                        "RegExp accessor called on a non-object receiver",
                    ))
                }
                Some(ObjectHost::NativeFunction(
                    function @ (NativeFunction::RegExpSymbolMatch
                    | NativeFunction::RegExpSymbolMatchAll
                    | NativeFunction::RegExpSymbolReplace
                    | NativeFunction::RegExpSymbolSearch
                    | NativeFunction::RegExpSymbolSplit),
                )) => {
                    // ECMA-262 22.2.6.8 step 2: `this` must be an Object, so the
                    // receiver is passed unboxed. Pins follow `call_native`.
                    let pinned = self.transient_roots.len();
                    self.transient_roots.extend(
                        arguments
                            .iter()
                            .chain(std::iter::once(&receiver))
                            .filter_map(|value| match value {
                                JsValue::Object(object) => Some(*object),
                                _ => None,
                            }),
                    );
                    let result = self.regexp_symbol_method(dom, function, &receiver, arguments);
                    self.transient_roots.truncate(pinned);
                    result
                }
                Some(ObjectHost::NativeFunction(NativeFunction::IteratorPrototypeIterator)) => {
                    Ok(receiver.clone())
                }
                Some(ObjectHost::NativeFunction(NativeFunction::AsyncIteratorPrototypeDispose)) => {
                    // GetMethod observes the original receiver. Even a nullish
                    // receiver must return a rejected promise, not throw here.
                    self.async_iterator_dispose(dom, &receiver)
                }
                Some(ObjectHost::NativeFunction(function)) => match &receiver {
                    JsValue::Object(object) => self.call_native(dom, function, *object, arguments),
                    primitive @ (JsValue::String(_)
                    | JsValue::Number(_)
                    | JsValue::Boolean(_)
                    | JsValue::BigInt(_)
                    | JsValue::Symbol(_))
                        if uses_primitive_receiver_native(function)
                            && (!matches!(primitive, JsValue::Symbol(_))
                                || matches!(
                                    function,
                                    NativeFunction::StrSplit
                                        | NativeFunction::StrReplace
                                        | NativeFunction::StrReplaceAll
                                        | NativeFunction::StrMatch
                                        | NativeFunction::StrMatchAll
                                        | NativeFunction::StrSearch
                                )) =>
                    {
                        let primitive = primitive.clone();
                        self.call_native_with_primitive_receiver(
                            dom, function, primitive, arguments,
                        )
                    }
                    // Iterator methods read `this` unchanged: a primitive is a TypeError, not a wrapper.
                    _ if crate::runtime::builtins::iterator::reads_receiver_unchanged(function) => {
                        Err(JsError::type_error(
                            "iterator method called on a non-object receiver",
                        ))
                    }
                    _ if crate::runtime::builtins::object::requires_object_receiver(function) => {
                        Err(JsError::type_error(
                            "Error.prototype.toString requires that 'this' be an Object",
                        ))
                    }
                    JsValue::Null | JsValue::Undefined
                        if matches!(
                            function,
                            NativeFunction::DocumentLocationGetter
                                | NativeFunction::DocumentLocationSetter
                                | NativeFunction::LocationHrefGetter
                                | NativeFunction::LocationHrefSetter
                        ) =>
                    {
                        Err(JsError::type_error(
                            "incompatible Location accessor receiver",
                        ))
                    }
                    JsValue::Null | JsValue::Undefined
                        if crate::runtime::builtins::array::is_array_prototype_method(function) =>
                    {
                        Err(JsError::type_error(
                            "Array.prototype method called on null or undefined",
                        ))
                    }
                    JsValue::Null | JsValue::Undefined => {
                        let global = self.realm.global_object();
                        self.call_native(dom, function, global, arguments)
                    }
                    _ => {
                        let receiver =
                            self.coerce_member_base(&receiver, &format!("{function:?} receiver"))?;
                        self.call_native(dom, function, receiver, arguments)
                    }
                },
                Some(ObjectHost::BoundFunction { function, receiver }) => {
                    self.call_native(dom, function, receiver, arguments)
                }
                Some(ObjectHost::BoundCallable {
                    target,
                    receiver,
                    arguments: bound_arguments,
                }) => {
                    let mut combined = bound_arguments;
                    combined.extend_from_slice(arguments);
                    self.call_with_this(dom, target, &combined, receiver)
                }
                Some(ObjectHost::Proxy { .. }) => self.proxy_call(dom, callee, receiver, arguments),
                Some(ObjectHost::UserFunction(index)) => {
                    if self
                        .functions
                        .get(index)
                        .and_then(|function| function.class.as_ref())
                        .is_some_and(|class| class.constructor)
                    {
                        return Err(JsError::type_error(
                            "class constructor cannot be invoked without 'new'",
                        ));
                    }
                    self.call_user(dom, callee, index, arguments, receiver, true)
                }
                Some(ObjectHost::ArrowFunction(index)) => {
                    self.call_user(dom, callee, index, arguments, receiver, false)
                }
                Some(ObjectHost::AsyncResume {
                    coroutine,
                    rejected,
                }) => {
                    let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    let resume = if rejected {
                        Resume::Throw(value)
                    } else {
                        Resume::Next(value)
                    };
                    self.async_continue(dom, coroutine, resume);
                    Ok(JsValue::Undefined)
                }
                Some(ObjectHost::AsyncFromSyncValue { done }) => {
                    let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    self.iteration_result(value, done)
                }
                Some(ObjectHost::AsyncFromSyncClose { iterator }) => {
                    let reason = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    // IteratorClose with a throw completion: errors from closing are dropped.
                    let _ = self.close_iterator_object(dom, iterator);
                    Err(JsError::thrown(reason))
                }
                Some(ObjectHost::PromiseSettler {
                    promise,
                    fulfilled,
                    pair,
                }) => {
                    let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    self.call_promise_settler(dom, promise, fulfilled, pair, &value)?;
                    Ok(JsValue::Undefined)
                }
                Some(ObjectHost::AutoAccessor { storage, setter }) => {
                    self.call_auto_accessor(storage, setter, &receiver, arguments)
                }
                Some(ObjectHost::CapturedStackAccessor { setter }) => {
                    self.captured_stack_accessor(dom, setter, &receiver, arguments)
                }
                Some(ObjectHost::AsyncModuleStep { module, rejected }) => {
                    let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    self.async_module_step(dom, &module, rejected, &value);
                    Ok(JsValue::Undefined)
                }
                Some(ObjectHost::DynamicImportLinked {
                    module,
                    promise,
                    object,
                    phase,
                }) => {
                    self.continue_dynamic_import(dom, &module, promise, object, phase)?;
                    Ok(JsValue::Undefined)
                }
                Some(ObjectHost::DeferredModuleJoin {
                    promise,
                    remaining,
                    rejected,
                    ..
                }) => {
                    let count = remaining.get();
                    if count != 0 {
                        if rejected {
                            remaining.set(0);
                            let reason = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                            self.reject_promise(promise, &reason);
                        } else {
                            remaining.set(count - 1);
                            if count == 1 {
                                self.resolve_promise(promise, &JsValue::Undefined);
                            }
                        }
                    }
                    Ok(JsValue::Undefined)
                }
                Some(ObjectHost::ModuleNamespaceOf { module, deferred }) => self
                    .module_namespace(&module, deferred)
                    .map(JsValue::Object),
                Some(ObjectHost::ShadowRealmImportFulfilled { realm, export_name }) => {
                    let namespace = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    self.shadow_import_export(dom, realm, &namespace, &export_name)
                }
                Some(ObjectHost::ShadowRealmImportRejected) => Err(JsError::type_error(
                    "ShadowRealm.prototype.importValue could not load the module",
                )),
                _ => {
                    // A host call of a non-callable is a real TypeError on the
                    // platform, with a stack. Build it as an error object so the
                    // embedding can report where the call was made.
                    let keys = self
                        .realm
                        .own_property_names(callee)
                        .map(|names| names.join(","))
                        .unwrap_or_default();
                    let mut message = format!(
                        "value is not callable (callee host {:?}, keys [{keys}])",
                        self.realm.host(callee)
                    );
                    if Self::frame_offsets_enabled() {
                        use std::fmt::Write as _;
                        let _ = write!(message, " stack {:?}", self.debug_call_stack());
                    }
                    Err(
                        match self.construct_standard_error(ErrorKind::TypeError, &message) {
                            Ok(value) => JsError::thrown(value),
                            Err(error) => error,
                        },
                    )
                }
            }
        };
        self.calls_active = self.calls_active.saturating_sub(1);
        result
    }

    pub(super) fn function_call(
        &mut self,
        dom: &mut Dom,
        receiver: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let callable = Self::require_callable_object(receiver, &self.realm)?;
        let this_argument = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        self.call_with_this(
            dom,
            callable,
            arguments.get(1..).unwrap_or_default(),
            this_argument,
        )
    }

    pub(super) fn function_bind(
        &mut self,
        dom: &mut Dom,
        receiver: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = Self::require_callable_object(receiver, &self.realm)?;
        self.ensure_heap_capacity(1)?;
        let bound_receiver = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let bound_arguments = arguments.get(1..).unwrap_or_default().to_vec();
        let bound_count = bound_arguments.len() as f64;
        // §20.2.3.2 steps 5-6: `length` is the target's own `length` less the
        // bound count, never below zero. An absent or non-number length is 0,
        // and ToIntegerOrInfinity keeps an infinite length infinite.
        let has_length = self
            .own_descriptor(dom, target, &PropertyName::String("length".to_owned()))?
            .is_some();
        let target_length = match has_length
            .then(|| self.get_member(dom, target, "length"))
            .transpose()?
        {
            Some(JsValue::Number(number)) if !number.is_nan() => number.trunc(),
            _ => 0.0,
        };
        let length = (target_length - bound_count).max(0.0);
        // §20.2.3.2 steps 7-9: the name is "bound " followed by the target's
        // name, which counts as "" unless it is a string.
        let target_name = match self.get_member(dom, target, "name")? {
            JsValue::String(name) => name,
            _ => JsString::empty(),
        };
        let bound = self
            .realm
            .bound_callable(target, bound_receiver, bound_arguments);
        let metadata = |value: JsValue| PropertyDescriptor {
            empty_accessor: false,
            value,
            writable: false,
            getter: None,
            setter: None,
            enumerable: false,
            configurable: true,
        };
        self.realm
            .define_property(bound, "length", metadata(JsValue::Number(length)));
        self.realm.define_property(
            bound,
            "name",
            metadata(JsValue::String((format!("bound {target_name}")).into())),
        );
        Ok(JsValue::Object(bound))
    }

    fn tail_position_allowed(&self) -> bool {
        self.tail_call_frames
            .last()
            .is_some_and(|frame| frame.allowed && frame.depth == self.call_stack.len())
    }

    fn without_tail_position<R>(&mut self, body: impl FnOnce(&mut Self) -> R) -> R {
        let active = self
            .tail_call_frames
            .len()
            .checked_sub(1)
            .filter(|index| self.tail_call_frames[*index].depth == self.call_stack.len());
        let was_allowed =
            active.map(|index| std::mem::replace(&mut self.tail_call_frames[index].allowed, false));
        let result = body(self);
        if let (Some(index), Some(allowed)) = (active, was_allowed) {
            self.tail_call_frames[index].allowed = allowed;
        }
        result
    }

    /// ECMA-262 `HasCallInTailPosition`: only the chosen conditional/logical
    /// arm and the final comma operand inherit the return's tail position.
    fn evaluate_tail_expression(
        &mut self,
        dom: &mut Dom,
        expression: &Expr,
    ) -> Result<Completion, JsError> {
        match expression {
            Expr::Call {
                callee,
                arguments,
                strict,
                ..
            } => {
                self.consume_step()?;
                let roots = self.transient_roots.len();
                let result = (|| {
                    let (value, receiver) = self.call_reference(dom, callee)?;
                    self.pin_value(&value);
                    self.pin_value(&receiver);
                    let mut values = Vec::with_capacity(arguments.len());
                    for argument in arguments {
                        self.evaluate_argument(dom, argument, &mut values)?;
                    }
                    let target = Self::callable_callee(&value, callee)?;
                    // Direct intrinsic eval must retain the caller's environment.
                    if matches!(callee.as_ref(), Expr::Identifier(name) if name == "eval")
                        && self.is_intrinsic_eval(target)
                    {
                        let value = match values.first() {
                            Some(argument) => {
                                self.perform_eval(dom, argument.clone(), *strict, true)?
                            }
                            None => JsValue::Undefined,
                        };
                        return Ok(Completion::Return(value));
                    }
                    self.prepare_tail_call(target, receiver, values)
                })();
                self.transient_roots.truncate(roots);
                result
            }
            Expr::TaggedTemplate {
                tag,
                site,
                quasis,
                expressions,
                ..
            } => {
                self.consume_step()?;
                let roots = self.transient_roots.len();
                let result = (|| {
                    let (value, receiver) = self.call_reference(dom, tag)?;
                    self.pin_value(&value);
                    self.pin_value(&receiver);
                    let template = self.get_template_object(dom, site, quasis)?;
                    self.transient_roots.push(template);
                    let mut values = Vec::with_capacity(expressions.len() + 1);
                    values.push(JsValue::Object(template));
                    for expression in expressions {
                        self.evaluate_argument(dom, expression, &mut values)?;
                    }
                    let target = Self::callable_callee(&value, tag)?;
                    self.prepare_tail_call(target, receiver, values)
                })();
                self.transient_roots.truncate(roots);
                result
            }
            Expr::Conditional {
                condition,
                consequent,
                alternate,
                ..
            } => {
                self.consume_step()?;
                if self.evaluate(dom, condition)?.is_truthy() {
                    self.evaluate_tail_expression(dom, consequent)
                } else {
                    self.evaluate_tail_expression(dom, alternate)
                }
            }
            Expr::Binary {
                operator,
                left,
                right,
                ..
            } if matches!(
                operator,
                BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::Nullish
            ) =>
            {
                self.consume_step()?;
                let left = self.evaluate(dom, left)?;
                let use_right = match operator {
                    BinaryOp::LogicalAnd => left.is_truthy(),
                    BinaryOp::LogicalOr => !left.is_truthy(),
                    _ => matches!(left, JsValue::Null | JsValue::Undefined),
                };
                if use_right {
                    self.evaluate_tail_expression(dom, right)
                } else {
                    Ok(Completion::Return(left))
                }
            }
            Expr::Sequence(expressions) => {
                self.consume_step()?;
                let Some((last, prefix)) = expressions.split_last() else {
                    return Ok(Completion::Return(JsValue::Undefined));
                };
                for expression in prefix {
                    self.evaluate(dom, expression)?;
                }
                self.evaluate_tail_expression(dom, last)
            }
            Expr::OptionalChain(inner) => {
                self.consume_step()?;
                match self.evaluate_tail_expression(dom, inner) {
                    Err(error) if error.is_optional_short_circuit() => {
                        Ok(Completion::Return(JsValue::Undefined))
                    }
                    result => result,
                }
            }
            _ => self.evaluate(dom, expression).map(Completion::Return),
        }
    }

    fn prepare_tail_call(
        &mut self,
        callee: ObjectId,
        receiver: JsValue,
        arguments: Vec<JsValue>,
    ) -> Result<Completion, JsError> {
        // Callability is checked after argument evaluation, but before
        // PrepareForTailCall (ECMA-262 13.3.6.2).
        if !callee.is_html_dda() && !Self::is_callable_object(callee, &self.realm) {
            return Err(JsError::type_error("value of callee is not callable"));
        }
        let depth = self.call_stack.len();
        let frame = self
            .tail_call_frames
            .last_mut()
            .filter(|frame| frame.allowed && frame.depth == depth)
            .ok_or_else(|| JsError::type_error("no active tail-call frame"))?;
        frame.pending = Some(TailCallRequest {
            callee,
            receiver,
            arguments,
        });
        Ok(Completion::TailCall)
    }

    /// Replace an ordinary caller frame, rather than recursively growing the
    /// interpreter stack. Each subsequent user activation consumes a real
    /// call step, enters its own realm and binds its own this/new.target.
    fn run_tail_calls(
        &mut self,
        dom: &mut Dom,
        mut request: TailCallRequest,
        roots: usize,
    ) -> Result<JsValue, JsError> {
        let entry_realm = self.realm.current_realm();
        let previous_caller = self.caller_realms.last().copied();
        let mut result = (|| {
            loop {
                self.transient_roots.truncate(roots);
                self.transient_roots.push(request.callee);
                self.pin_value(&request.receiver);
                for argument in &request.arguments {
                    self.pin_value(argument);
                }
                let user = match self.realm.host_ref(request.callee) {
                    Some(ObjectHost::UserFunction(index)) => Some((*index, true)),
                    Some(ObjectHost::ArrowFunction(index)) => Some((*index, false)),
                    _ => None,
                };
                let forwarding = matches!(
                    self.realm.host_ref(request.callee),
                    Some(
                        ObjectHost::BoundCallable { .. }
                            | ObjectHost::Proxy { .. }
                            | ObjectHost::NativeFunction(
                                NativeFunction::FunctionCall
                                    | NativeFunction::FunctionApply
                                    | NativeFunction::ReflectApply
                            )
                    )
                );
                if user.is_none() && !forwarding {
                    // Other native and exotic callables still use the normal
                    // [[Call]] path after the old user activation is gone.
                    return self.call_with_this(
                        dom,
                        request.callee,
                        &request.arguments,
                        request.receiver,
                    );
                }
                let source_realm = self.realm.current_realm();
                let target_realm = self.call_execution_realm(request.callee);
                self.realm.enter_realm(target_realm);
                if let Some(caller) = self.caller_realms.last_mut() {
                    *caller = source_realm;
                }
                self.consume_step()?;
                if forwarding {
                    // These builtins do nothing after the forwarded Call
                    // returns. Preserve their exact arguments/trap operations
                    // without keeping a Rust recursion frame for each one.
                    request = self.prepare_forwarded_tail_call(dom, request)?;
                    continue;
                }
                let (index, create_arguments_binding) =
                    user.ok_or_else(|| JsError::type_error("invalid tail-call target"))?;
                if create_arguments_binding
                    && self
                        .functions
                        .get(index)
                        .and_then(|function| function.class.as_ref())
                        .is_some_and(|class| class.constructor)
                {
                    return Err(JsError::type_error(
                        "class constructor cannot be invoked without 'new'",
                    ));
                }
                let lexical = self
                    .functions
                    .get(index)
                    .and_then(|function| function.lexical_new_target);
                let scoped = lexical.is_some()
                    || matches!(self.new_target_stack.last(), Some(JsValue::Object(_)));
                if scoped {
                    self.new_target_stack
                        .push(lexical.map_or(JsValue::Undefined, JsValue::Object));
                }
                let outcome = self.invoke_user_activation(
                    dom,
                    request.callee,
                    index,
                    &request.arguments,
                    request.receiver,
                    create_arguments_binding,
                    true,
                );
                if scoped {
                    self.new_target_stack.pop();
                }
                match outcome? {
                    InvocationOutcome::Value(value) => return Ok(value),
                    InvocationOutcome::Tail(next) => request = next,
                }
            }
        })();
        if self.realm.current_realm() != entry_realm {
            result = self.thrown_in_current_realm(result);
            self.realm.enter_realm(entry_realm);
        }
        if let (Some(previous), Some(caller)) = (previous_caller, self.caller_realms.last_mut()) {
            *caller = previous;
        }
        self.transient_roots.truncate(roots);
        result
    }

    fn prepare_forwarded_tail_call(
        &mut self,
        dom: &mut Dom,
        request: TailCallRequest,
    ) -> Result<TailCallRequest, JsError> {
        let TailCallRequest {
            callee,
            receiver,
            arguments,
        } = request;
        match self.realm.host(callee) {
            Some(ObjectHost::BoundCallable {
                target,
                receiver,
                arguments: mut bound,
            }) => {
                bound.extend(arguments);
                Ok(TailCallRequest {
                    callee: target,
                    receiver,
                    arguments: bound,
                })
            }
            Some(ObjectHost::NativeFunction(NativeFunction::FunctionCall)) => {
                let callable = Self::require_callable_object(&receiver, &self.realm)?;
                let mut arguments = arguments.into_iter();
                let receiver = arguments.next().unwrap_or(JsValue::Undefined);
                Ok(TailCallRequest {
                    callee: callable,
                    receiver,
                    arguments: arguments.collect(),
                })
            }
            Some(ObjectHost::NativeFunction(NativeFunction::FunctionApply)) => {
                let callable = Self::require_callable_object(&receiver, &self.realm)?;
                let receiver = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                let arguments = match arguments.get(1) {
                    None | Some(JsValue::Undefined | JsValue::Null) => Vec::new(),
                    Some(list) => self.create_list_from_array_like(dom, list)?,
                };
                Ok(TailCallRequest {
                    callee: callable,
                    receiver,
                    arguments,
                })
            }
            Some(ObjectHost::NativeFunction(NativeFunction::ReflectApply)) => {
                let target = Self::require_callable_object(
                    required_argument(&arguments, 0, "Reflect.apply")?,
                    &self.realm,
                )?;
                let receiver = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
                let list = required_argument(&arguments, 2, "Reflect.apply")?;
                let arguments = self.create_list_from_array_like(dom, list)?;
                Ok(TailCallRequest {
                    callee: target,
                    receiver,
                    arguments,
                })
            }
            Some(ObjectHost::Proxy { .. }) => {
                let (target, handler) = self.proxy_slots(callee, "apply")?;
                self.transient_roots.extend([target, handler]);
                if let Some(trap) = self.proxy_trap(dom, handler, "apply")? {
                    self.transient_roots.push(trap);
                    let list = self.create_array_from_values(&arguments)?;
                    Ok(TailCallRequest {
                        callee: trap,
                        receiver: JsValue::Object(handler),
                        arguments: vec![JsValue::Object(target), receiver, JsValue::Object(list)],
                    })
                } else {
                    Ok(TailCallRequest {
                        callee: target,
                        receiver,
                        arguments,
                    })
                }
            }
            _ => Err(JsError::type_error("invalid forwarded tail-call target")),
        }
    }

    /// Call the user function object `callee`, whose code is `index`. The
    /// callee is needed when the call starts a generator: its `prototype`
    /// property becomes the generator object's prototype.
    fn call_user(
        &mut self,
        dom: &mut Dom,
        callee: ObjectId,
        index: usize,
        arguments: &[JsValue],
        receiver: JsValue,
        create_arguments_binding: bool,
    ) -> Result<JsValue, JsError> {
        let tail_roots = self.transient_roots.len();
        // Ordinary calls hide the caller's new.target. An arrow can outlive
        // its declaring constructor, so restore its captured target instead.
        let lexical = self.functions.get(index).and_then(|f| f.lexical_new_target);
        let scoped =
            lexical.is_some() || matches!(self.new_target_stack.last(), Some(JsValue::Object(_)));
        if scoped {
            self.new_target_stack
                .push(lexical.map_or(JsValue::Undefined, JsValue::Object));
        }
        let result = self.invoke_user_activation(
            dom,
            callee,
            index,
            arguments,
            receiver,
            create_arguments_binding,
            true,
        );
        if scoped {
            self.new_target_stack.pop();
        }
        match result? {
            InvocationOutcome::Value(value) => Ok(value),
            InvocationOutcome::Tail(request) => self.run_tail_calls(dom, request, tail_roots),
        }
    }

    fn invoke_user_body(
        &mut self,
        dom: &mut Dom,
        callee: ObjectId,
        index: usize,
        arguments: &[JsValue],
        receiver: JsValue,
        create_arguments_binding: bool,
    ) -> Result<JsValue, JsError> {
        // Constructor continuations still have to implement [[Construct]]'s
        // this/return-value checks. They cannot be replaced by an ordinary call.
        match self.invoke_user_activation(
            dom,
            callee,
            index,
            arguments,
            receiver,
            create_arguments_binding,
            false,
        )? {
            InvocationOutcome::Value(value) => Ok(value),
            InvocationOutcome::Tail(_) => {
                Err(JsError::type_error("tail call escaped a constructor"))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_user_activation(
        &mut self,
        dom: &mut Dom,
        callee: ObjectId,
        index: usize,
        arguments: &[JsValue],
        receiver: JsValue,
        create_arguments_binding: bool,
        allow_tail: bool,
    ) -> Result<InvocationOutcome, JsError> {
        let function = self
            .functions
            .get(index)
            .cloned()
            .ok_or_else(|| JsError::type_error("function object refers to unknown code"))?;
        // Class methods and constructors are strict: a nullish `this` stays
        // undefined instead of falling back to the global object.
        let receiver = if function.strict {
            receiver
        } else {
            match receiver {
                JsValue::Undefined | JsValue::Null => JsValue::Object(self.realm.global_object()),
                JsValue::Object(object) => JsValue::Object(object),
                // OrdinaryCallBindThis (ECMA-262 10.2.1.2): a primitive `this` is boxed.
                primitive => JsValue::Object(self.to_object(&primitive)?),
            }
        };
        // A proved pure scalar function cannot observe the call record, its
        // captured scope chain, class context, this binding or arguments object.
        // Receiver conversion above still runs even for this tier; unsupported
        // functions/arguments enter the complete, unmodified AST activation.
        if let Some(result) = self.try_numeric_bytecode_call(&function, index, arguments) {
            return result.map(InvocationOutcome::Value);
        }
        // The parameter record is built before the scope swap, so a failed
        // allocation of the arguments object leaves the caller's frame untouched.
        let call_environment = if let Some(environment) = self.call_environment_pool.pop() {
            {
                let mut record = environment.borrow_mut();
                record.bindings.clear();
                record.function_scope = true;
                record.simple_catch_parameter = None;
                record.deletable.clear();
                record.parameter_scope = false;
                record.imports.clear();
                record.module = None;
                record.with_object = None;
                record.disposables.clear();
            }
            environment
        } else {
            Rc::new(RefCell::new(EnvironmentRecord {
                function_scope: true,
                ..EnvironmentRecord::default()
            }))
        };
        {
            let mut call_environment = call_environment.borrow_mut();
            // Every non-arrow function binds its own `this`; a derived
            // constructor starts with an uninitialized binding that `super()`
            // replaces, so reading `this` before then is a ReferenceError.
            if !function.arrow {
                let derived_constructor = function
                    .class
                    .as_ref()
                    .is_some_and(|class| class.constructor && class.derived);
                call_environment.bindings.insert(
                    self.this_binding_key.clone(),
                    Binding {
                        value: receiver.clone(),
                        mutable: true,
                        initialized: !derived_constructor,
                        kind: VariableKind::Var,
                    },
                );
            }
            // A parameter list with any default initializer is "non-simple" per
            // spec: every parameter binding is created uninitialized first so a
            // default that reads a later (or its own) parameter observes the
            // temporal dead zone instead of an outer binding.
            if function.has_defaults {
                for parameter in function.parameters.iter() {
                    call_environment.bindings.insert(
                        parameter.clone(),
                        Binding {
                            value: JsValue::Undefined,
                            mutable: true,
                            initialized: false,
                            kind: VariableKind::Var,
                        },
                    );
                }
            }
        }
        // The arguments object links to the parameter record, so it is made
        // once that record exists. A failed allocation returns before the
        // scope swap below. The values it copies and the receiver are pinned
        // while it may collect garbage. A body that never names `arguments` cannot
        // observe the object, so it is skipped. In FunctionDeclarationInstantiation
        // (ECMA-262 10.2.11) a parameter named `arguments` means none is needed.
        let arguments_needed = create_arguments_binding
            && function.uses_arguments
            && !function
                .parameters
                .iter()
                .any(|parameter| &**parameter == "arguments");
        if arguments_needed {
            let pinned = self.transient_roots.len();
            self.transient_roots.extend(
                arguments
                    .iter()
                    .chain(std::iter::once(&receiver))
                    .filter_map(|value| match value {
                        JsValue::Object(object) => Some(*object),
                        _ => None,
                    }),
            );
            let created =
                self.create_arguments_object(callee, &function, arguments, &call_environment);
            self.transient_roots.truncate(pinned);
            call_environment.borrow_mut().bindings.insert(
                self.arguments_binding_key.clone(),
                Binding {
                    value: JsValue::Object(created?),
                    mutable: true,
                    initialized: true,
                    kind: VariableKind::Var,
                },
            );
        }
        let mut call_chain = self.environment_pool.pop().unwrap_or_default();
        call_chain.clear();
        call_chain.extend_from_slice(&function.captured_environment);
        call_chain.push(call_environment.clone());
        let previous_environment = std::mem::replace(&mut self.environment, call_chain);
        // The caller's chain is still reachable only from this Rust frame, so
        // park the whole vector in the reported roots instead of cloning each
        // environment into them.
        self.suspended_environments.push(previous_environment);
        // `super` and `#name` resolve through the class context the function
        // was created in. An arrow's `class` was captured from the frame around
        // it, so arrows and nested functions see their lexical class, not the
        // caller's. A non-arrow function is its own function context: a method
        // has `super`, and a derived constructor has `super()`. An arrow keeps the
        // context it was created in.
        let this_context = if function.arrow {
            function.this_context
        } else {
            ThisContext {
                function: true,
                method: function
                    .class
                    .as_ref()
                    .is_some_and(|class| class.home_object.is_some()),
                derived_constructor: function
                    .class
                    .as_ref()
                    .is_some_and(|class| class.constructor && class.derived),
                class_field_initializer: false,
            }
        };
        let class_context = ClassFrame {
            function: function.class.clone(),
            private_scope: function.private_scope.clone(),
            this_context,
            // A call runs the function's own code, strict or sloppy as written.
            strict: function.strict,
        };
        self.class_frames.push(class_context);
        // The label is symbolic: formatting, the anonymous-name fallback and
        // the `RENDER_JS_FRAME_OFFSETS` diagnostic suffix are only paid for
        // when a trace is rendered.
        self.call_stack.push(CallFrame::Function(index));
        // Proper tail positions exist only in strict ordinary function code
        // (not generators or async functions). Pending disposal is a real
        // continuation and cannot be discarded before the call returns.
        let tail_frame = allow_tail
            && function.strict
            && function.kind == FunctionKind::Normal
            && !function.has_disposables
            && !function
                .class
                .as_ref()
                .is_some_and(|class| class.constructor);
        if tail_frame {
            self.tail_call_frames.push(TailCallFrame {
                depth: self.call_stack.len(),
                allowed: true,
                pending: None,
            });
        }
        // Parameter expressions may run eval code, which sees this record as its
        // variable environment; see `EnvironmentRecord::parameter_scope`.
        call_environment.borrow_mut().parameter_scope = true;
        let bound = self.bind_parameters(dom, &function, arguments, &call_environment);
        call_environment.borrow_mut().parameter_scope = false;
        let prepared =
            bound.and_then(|()| self.instantiate_function_body(&function, &call_environment));
        let result = match prepared {
            Ok(()) if function.kind.is_coroutine() => self
                .start_coroutine(dom, callee, index, &function, &call_environment)
                .map(Completion::Return),
            Ok(()) if function.has_disposables => {
                // The body's own scope is the innermost one now, and its `using`
                // resources are disposed when the body is left.
                let scope = self.environment.last().cloned();
                let result = self.evaluate_statements(dom, &function.body);
                match scope {
                    Some(scope) => self.dispose_scope(dom, &scope, result),
                    None => result,
                }
            }
            Ok(()) => self.evaluate_statements(dom, &function.body),
            // An async function reports a failing parameter list through its
            // promise rather than by throwing (ECMA-262 §10.2.1.1).
            Err(error) if function.kind == FunctionKind::Async => {
                self.rejected_promise_for(&error).map(Completion::Return)
            }
            Err(error) => Err(error),
        };
        let tail = if tail_frame {
            self.tail_call_frames.pop().and_then(|frame| frame.pending)
        } else {
            None
        };
        self.call_stack.pop();
        self.class_frames.pop();
        // A constructor's `[[Construct]]` result is its final `this`
        // (a base constructor's pre-created instance, or the object a
        // derived constructor received from `super()`). Ordinary calls never
        // read the binding, so they do not borrow the record or clone `this`.
        let constructor = function
            .class
            .as_ref()
            .is_some_and(|class| class.constructor);
        let (final_this, this_initialized) = if constructor {
            let environment = call_environment.borrow();
            let binding = environment.bindings.get("this");
            (
                binding.map(|binding| binding.value.clone()),
                binding.is_some_and(|binding| binding.initialized),
            )
        } else {
            (None, false)
        };
        let previous_environment = self.suspended_environments.pop().unwrap_or_default();
        let mut finished_chain = std::mem::replace(&mut self.environment, previous_environment);
        if self.environment_pool.len() < 32 {
            finished_chain.clear();
            self.environment_pool.push(finished_chain);
        }
        let call_environment_uncaptured = Rc::strong_count(&call_environment) == 1;
        if !call_environment_uncaptured
            && !function.arrow
            && function.kind == FunctionKind::Normal
            && function.simple_parameters
            && function.class.is_none()
            && let Some(plan) = &function.activation
        {
            let dead = plan
                .dead_after_return
                .get_or_init(|| self.dead_closure_bindings(&function, plan));
            if !dead.is_empty() {
                let mut environment = call_environment.borrow_mut();
                for name in dead {
                    environment.bindings.remove(name);
                }
            }
        }
        let outcome = result.and_then(|completion| match completion {
            Completion::Normal(_) if constructor => Ok(InvocationOutcome::Value(
                final_this.unwrap_or(JsValue::Undefined),
            )),
            Completion::Normal(_) => Ok(InvocationOutcome::Value(JsValue::Undefined)),
            // `return;` (or `return undefined`) from a constructor yields its `this`
            // once it is set. Before that, the undefined result lets the caller
            // throw the derived constructor's ReferenceError.
            Completion::Return(JsValue::Undefined) if constructor && this_initialized => Ok(
                InvocationOutcome::Value(final_this.unwrap_or(JsValue::Undefined)),
            ),
            Completion::Return(value) => Ok(InvocationOutcome::Value(value)),
            Completion::TailCall => tail
                .map(InvocationOutcome::Tail)
                .ok_or_else(|| JsError::type_error("tail call lost its prepared request")),
            Completion::Break(..) | Completion::Continue(..) => Err(JsError::new(
                JsErrorKind::Syntax,
                "loop control escaped a function body",
                None,
            )),
        });
        if call_environment_uncaptured && self.call_environment_pool.len() < 32 {
            let reusable = match call_environment.try_borrow_mut() {
                Ok(mut environment) if environment.bindings.capacity() <= 128 => {
                    environment.bindings.clear();
                    true
                }
                _ => false,
            };
            if reusable {
                self.call_environment_pool.push(call_environment);
            }
        }
        outcome
    }

    /// Keep all parameter bindings: a mapped arguments object may have
    /// escaped even if no closure names the parameter. Only release locals
    /// declared by this activation and its implicit arguments object. All
    /// closures still share one record for the remaining mutable bindings.
    fn dead_closure_bindings(
        &self,
        function: &UserFunction,
        plan: &ActivationPlan,
    ) -> Box<[types::BindingKey]> {
        let Some(references) = crate::parser::closure_references(&function.body) else {
            return Box::default();
        };
        plan.vars
            .iter()
            .chain(plan.lexical.iter().map(|(name, _)| name))
            .chain(
                function
                    .uses_arguments
                    .then_some(&self.arguments_binding_key),
            )
            .filter(|name| {
                !name.starts_with('\0')
                    && !references.contains(name.as_ref())
                    && !function.parameters.contains(name)
            })
            .cloned()
            .collect()
    }

    /// `CreateMappedArgumentsObject` (ECMA-262 10.4) for a sloppy function with a
    /// simple parameter list, and `CreateUnmappedArgumentsObject` otherwise.
    /// `environment` is the call's parameter record, which a mapped object's
    /// indices link to.
    fn create_arguments_object(
        &mut self,
        callee: ObjectId,
        function: &UserFunction,
        arguments: &[JsValue],
        environment: &Environment,
    ) -> Result<ObjectId, JsError> {
        self.ensure_heap_capacity(1)?;
        // A parameter list is simple (IsSimpleParameterList) when it has no
        // defaults, no rest element and no destructuring; only a sloppy function
        // with a simple list gets a mapped object.
        let map = (function.simple_parameters && !function.strict).then(|| {
            // CreateMappedArgumentsObject: a repeated parameter name maps only at its
            // last position, and an index maps only when an argument was passed for it;
            // the shared plan carries both facts without per-call maps.
            ArgumentsMap::new(
                environment.clone(),
                function.arguments_plan.clone(),
                arguments.len(),
            )
        });
        Ok(self.realm.create_arguments_object(map, arguments, callee))
    }

    /// Bind a user function's parameters in order. Each parameter takes its
    /// positional argument, except that an absent or `undefined` argument
    /// evaluates the parameter's default initializer in the environment
    /// built so far, so later defaults see earlier bindings. The final rest
    /// parameter collects the remaining arguments into an array.
    fn bind_parameters(
        &mut self,
        dom: &mut Dom,
        function: &UserFunction,
        arguments: &[JsValue],
        call_environment: &Environment,
    ) -> Result<(), JsError> {
        // A simple parameter list binds positional values with no initializer
        // or pattern to run in between. All ordinary calls take this path, so
        // it binds the whole list under one record borrow.
        if function.simple_parameters {
            let mut environment = call_environment.borrow_mut();
            for (index, parameter) in function.parameters.iter().enumerate() {
                let value = arguments.get(index).cloned().unwrap_or(JsValue::Undefined);
                environment.bindings.insert(
                    parameter.clone(),
                    Binding {
                        value,
                        mutable: true,
                        initialized: true,
                        kind: VariableKind::Var,
                    },
                );
            }
            return Ok(());
        }
        for (index, parameter) in function.parameters.iter().enumerate() {
            let value = if function.rest && index + 1 == function.parameters.len() {
                let rest =
                    self.create_array_from_values(arguments.get(index..).unwrap_or_default())?;
                JsValue::Object(rest)
            } else {
                match arguments.get(index) {
                    Some(argument) if !matches!(argument, JsValue::Undefined) => argument.clone(),
                    _ => match function.defaults.get(index).and_then(Option::as_ref) {
                        Some(default) => self.evaluate_named(dom, default, parameter)?,
                        None => JsValue::Undefined,
                    },
                }
            };
            {
                let mut environment = call_environment.borrow_mut();
                match environment.bindings.get_mut(&**parameter) {
                    Some(binding) => {
                        binding.value = value;
                        binding.initialized = true;
                    }
                    None => {
                        environment.bindings.insert(
                            parameter.clone(),
                            Binding {
                                value,
                                mutable: true,
                                initialized: true,
                                kind: VariableKind::Var,
                            },
                        );
                    }
                }
            }
            // A destructuring parameter binds right after its argument
            // (ECMA-262 10.2.11 step 25), so an error in the pattern throws
            // from the call itself, including for generators.
            if let Some(Some(declaration)) = function.patterns.get(index) {
                self.instantiate_statements(std::slice::from_ref(declaration))?;
                self.evaluate_statements(dom, std::slice::from_ref(declaration))?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn call_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let _slow_trace = Self::native_slow_trace_enabled().then(|| NativeSlowTrace {
            function,
            started: std::time::Instant::now(),
        });
        if Self::native_trace_enabled() {
            eprintln!(
                "[native] {function:?} receiver={:?} args={}",
                self.realm.host(receiver),
                arguments.len()
            );
        }
        // ECMA-262 does not specify when memory is reclaimed, so this runtime
        // defines it: an active call frame's arguments are reachable, exactly
        // like the variable environments the collector already treats as roots.
        // Without that, a value the caller computed into a Rust argument — a
        // `ToObject` wrapper, a freshly built array — could be swept while the
        // callee is still reading it. Pins taken here are released when the
        // dispatch returns, and a `ToObject` wrapper's pin survives until the
        // outermost frame unwinds, which is when no frame can still read it.
        let pinned = self.transient_roots.len();
        self.transient_roots
            .extend(arguments.iter().filter_map(|argument| match argument {
                JsValue::Object(object) => Some(*object),
                _ => None,
            }));
        self.call_stack.push(CallFrame::Native(function));
        let result = self.call_native_dispatch(dom, function, receiver, arguments);
        self.call_stack.pop();
        self.transient_roots.truncate(pinned);
        result
    }

    /// Run a builtin whose receiver is a primitive without allocating the
    /// wrapper `ToObject` would create. The primitive lives in
    /// `primitive_receiver` while the native runs; the saved value restores the
    /// outer call when a nested call or user callback changes it.
    fn call_native_with_primitive_receiver(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let previous = self.primitive_receiver.replace(receiver);
        let placeholder = self.realm.global_object();
        let result = self.call_native(dom, function, placeholder, arguments);
        self.primitive_receiver = previous;
        result
    }

    pub(super) fn require_callable_object(
        value: &JsValue,
        realm: &Realm,
    ) -> Result<ObjectId, JsError> {
        let object = Self::require_object(value)?;
        if Self::is_callable_object(object, realm) {
            Ok(object)
        } else {
            Err(JsError::type_error(format!(
                "value is not callable (callee host {:?})",
                realm.host(object)
            )))
        }
    }

    pub(super) fn is_callable_object(object: ObjectId, realm: &Realm) -> bool {
        match realm.host(object) {
            // A proxy is callable exactly when its target is (ECMA-262 10.5.12).
            Some(ObjectHost::Proxy { target, .. }) => Self::is_callable_object(target, realm),
            host => host.is_some_and(|host| host.is_callable()),
        }
    }

    /// Whether a node is an HTML `script` element (the `text` IDL attribute's
    /// brand). Namespace matters: an SVG `script` has no such attribute here.
    fn is_script_element(dom: &Dom, node: render_dom::NodeId) -> bool {
        matches!(
            dom.node(node).map(render_dom::Node::kind),
            Some(render_dom::NodeKind::Element(element))
                if element.local_name == "script"
                    && element.namespace == render_dom::Namespace::Html
        )
    }

    /// Whether a node owns a style sheet: an HTML `style` element, or a `link`
    /// whose `rel` includes the `stylesheet` token (CSSOM §6.1, HTML §4.2.4).
    fn is_style_sheet_owner(dom: &Dom, node: render_dom::NodeId) -> bool {
        let Some(render_dom::NodeKind::Element(element)) =
            dom.node(node).map(render_dom::Node::kind)
        else {
            return false;
        };
        if element.namespace != render_dom::Namespace::Html {
            return false;
        }
        match element.local_name.as_str() {
            "style" => true,
            "link" => dom
                .attribute(node, "rel")
                .ok()
                .flatten()
                .is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|token| token.eq_ignore_ascii_case("stylesheet"))
                }),
            _ => false,
        }
    }

    /// Accept an object receiver for member access, wrapping primitives that
    /// carry methods (strings) instead of rejecting them outright.
    /// `GetV` for a primitive base without first materialising a wrapper
    /// object. Every `"str".charAt(i)` and `(1).toFixed(2)` used to allocate a
    /// short-lived wrapper, look the method up through it and box the receiver
    /// again for the call; on string-heavy bundles that churn alone dominated
    /// GC. String length and indexed code units answer directly, and an
    /// ordinary prototype data property is read straight from the prototype
    /// chain. Only an accessor (whose getter needs a boxed `this`) or an
    /// uncommon exotic member falls back to `ToObject` + `get_member`.
    pub(super) fn get_primitive_member(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
        property: &str,
    ) -> Result<JsValue, JsError> {
        let prototype = match value {
            JsValue::String(text) => {
                if property == "length" {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "string lengths stay far below any precision boundary"
                    )]
                    return Ok(JsValue::Number(text.len() as f64));
                }
                if let Some(index) = canonical_index(property) {
                    let index = index as usize;
                    if index < text.len() {
                        return Ok(JsValue::String(JsString::from_unit(
                            text.unit_at(index).unwrap_or(0),
                        )));
                    }
                }
                self.realm.string_prototype()
            }
            JsValue::Number(_) => self.realm.number_primitive_prototype(),
            JsValue::Boolean(_) => self.realm.boolean_primitive_prototype(),
            JsValue::BigInt(_) => self.realm.bigint_prototype(),
            // A symbol's members live on Symbol.prototype either way; boxing
            // is rare enough for symbols and keeps SymbolInstance brand checks
            // working without adding another special case here.
            JsValue::Symbol(_) => return self.boxed_primitive_member(dom, value, property),
            JsValue::Null | JsValue::Undefined | JsValue::Object(_) => {
                return self.boxed_primitive_member(dom, value, property);
            }
        };
        if let Some(descriptor) = self.realm.get_descriptor(prototype, property)
            && !descriptor.is_accessor()
        {
            return Ok(descriptor.value);
        }
        self.boxed_primitive_member(dom, value, property)
    }

    fn boxed_primitive_member(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
        property: &str,
    ) -> Result<JsValue, JsError> {
        let object = self.to_object(value)?;
        self.get_member(dom, object, property)
    }

    pub(super) fn coerce_member_base(
        &mut self,
        value: &JsValue,
        context: &str,
    ) -> Result<ObjectId, JsError> {
        match value {
            JsValue::Object(object) => Ok(*object),
            JsValue::Null | JsValue::Undefined => Err(JsError::type_error(format!(
                "Cannot read properties of {} (reading '{}')",
                if matches!(value, JsValue::Null) {
                    "null"
                } else {
                    "undefined"
                },
                context.trim_start_matches('.')
            ))),
            _ => self.to_object(value),
        }
    }

    /// Coerces the base of a computed property write/read-in-progress. The key
    /// is converted to text only when the base is nullish and the `TypeError`
    /// message names it; an ordinary write leaves the key for `ToPropertyKey`.
    fn coerce_member_base_for_key(
        &mut self,
        base: &JsValue,
        key: &JsValue,
    ) -> Result<ObjectId, JsError> {
        match base {
            JsValue::Object(object) => Ok(*object),
            JsValue::Null | JsValue::Undefined => {
                let text = key.to_js_string();
                text.with_key(|text| self.coerce_member_base(base, text))
            }
            _ => self.to_object(base),
        }
    }

    /// ECMA-262 `ToObject` (§7.1.18): every primitive except `null` and
    /// `undefined` boxes into a fresh wrapper whose `[[Prototype]]` is the
    /// matching `%TypeName%.prototype%`, so `valueOf`/`toString` stay on the
    /// prototype and the Number/Boolean wrappers own no properties at all.
    ///
    /// `ToObject` deliberately does not cache: `Object(1) !== Object(1)` in
    /// every engine, so each call allocates its own wrapper. The one cached
    /// wrapper in this runtime is the `Symbol`-as-property-key object built by
    /// `get_symbol_value`, which is a different operation.
    pub(crate) fn to_object(&mut self, value: &JsValue) -> Result<ObjectId, JsError> {
        let object = match value {
            JsValue::Object(object) => return Ok(*object),
            JsValue::String(text) => {
                self.ensure_heap_capacity(1)?;
                self.realm.string_wrapper(text.clone())
            }
            JsValue::Number(number) => {
                self.ensure_heap_capacity(1)?;
                self.realm.number_primitive_wrapper(*number, None)
            }
            JsValue::BigInt(number) => {
                self.ensure_heap_capacity(1)?;
                self.realm.bigint_primitive_wrapper(number.clone())
            }
            JsValue::Boolean(flag) => {
                self.ensure_heap_capacity(1)?;
                self.realm.boolean_primitive_wrapper(*flag)
            }
            JsValue::Symbol(symbol) => {
                self.ensure_heap_capacity(1)?;
                self.realm.symbol_instance_wrapper(symbol.clone())
            }
            JsValue::Null | JsValue::Undefined => {
                return Err(JsError::type_error(
                    "cannot convert null or undefined to object",
                ));
            }
        };
        // Nothing script-visible holds this wrapper yet, so pin it: a later
        // allocation in the same builtin may collect, and a swept slot reads
        // back as a prototype-less tombstone.
        self.transient_roots.push(object);
        Ok(object)
    }
}

/// Whether `function` reads a primitive receiver through the runtime's
/// primitive-receiver helpers and therefore must not be boxed first. Keep this
/// list to builtins that consume or explicitly forward the primitive receiver:
/// generic `Array.prototype` methods called on
/// a primitive still take the wrapper path so their ordinary-object
/// coercions stay observable.
fn uses_primitive_receiver_native(function: NativeFunction) -> bool {
    matches!(
        function,
        NativeFunction::StrCharAt
            | NativeFunction::StrCharCodeAt
            | NativeFunction::StrCodePointAt
            | NativeFunction::StrAt
            | NativeFunction::StrIndexOf
            | NativeFunction::StrLastIndexOf
            | NativeFunction::StrIncludes
            | NativeFunction::StrStartsWith
            | NativeFunction::StrEndsWith
            | NativeFunction::StrSlice
            | NativeFunction::StrSubstring
            | NativeFunction::StringSubstr
            | NativeFunction::StrConcat
            | NativeFunction::StrToLowerCase
            | NativeFunction::StrToUpperCase
            | NativeFunction::StrToLocaleLowerCase
            | NativeFunction::StrToLocaleUpperCase
            | NativeFunction::StrTrim
            | NativeFunction::StrTrimStart
            | NativeFunction::StrTrimEnd
            | NativeFunction::StrRepeat
            | NativeFunction::StrLocaleCompare
            | NativeFunction::StrNormalize
            | NativeFunction::StrSplit
            | NativeFunction::StrReplace
            | NativeFunction::StrReplaceAll
            | NativeFunction::StrMatch
            | NativeFunction::StrMatchAll
            | NativeFunction::StrSearch
            | NativeFunction::StrHtml(_)
            | NativeFunction::StrToString
            | NativeFunction::StrIterator
            | NativeFunction::StrIsWellFormed
            | NativeFunction::StrToWellFormed
            | NativeFunction::NumToFixed
            | NativeFunction::NumToExponential
            | NativeFunction::NumToPrecision
            | NativeFunction::NumToLocaleString
            | NativeFunction::NumToString
            | NativeFunction::NumValueOf
            | NativeFunction::BoolToString
            | NativeFunction::BoolValueOf
            | NativeFunction::BigIntToString
            | NativeFunction::BigIntToLocaleString
            | NativeFunction::BigIntValueOf
    )
}

/// Byte offset a parsed expression node carries for diagnostics, when the
/// variant is a positioned struct variant.
pub(super) fn expr_offset(expression: &Expr) -> Option<usize> {
    match expression {
        Expr::RegexLiteral { offset, .. }
        | Expr::Function { offset, .. }
        | Expr::Arrow { offset, .. }
        | Expr::Unary { offset, .. }
        | Expr::Binary { offset, .. }
        | Expr::Conditional { offset, .. }
        | Expr::Update { offset, .. }
        | Expr::Member { offset, .. }
        | Expr::ComputedMember { offset, .. }
        | Expr::New { offset, .. }
        | Expr::Call { offset, .. }
        | Expr::TaggedTemplate { offset, .. }
        | Expr::Assignment { offset, .. }
        | Expr::Class { offset, .. }
        | Expr::SuperMember { offset, .. }
        | Expr::SuperComputedMember { offset, .. }
        | Expr::SuperCall { offset, .. }
        | Expr::PrivateMember { offset, .. }
        | Expr::PrivateIn { offset, .. }
        | Expr::CompoundAssignment { offset, .. }
        | Expr::LogicalAssignment { offset, .. } => Some(*offset),
        Expr::Literal(_)
        | Expr::Elision
        | Expr::This
        | Expr::Identifier(_)
        | Expr::Object { .. }
        | Expr::Array { .. }
        | Expr::Spread(_)
        | Expr::OptionalChain(_)
        | Expr::OptionalGuard(_)
        | Expr::Await(_)
        | Expr::Yield { .. }
        | Expr::NewTarget
        | Expr::Sequence(_) => None,
    }
}

/// Byte offset a parsed statement node carries for diagnostics.
pub(super) fn statement_offset(statement: &Statement) -> Option<usize> {
    match statement {
        Statement::Variable { offset, .. }
        | Statement::VariableList { offset, .. }
        | Statement::Function { offset, .. }
        | Statement::Try { offset, .. }
        | Statement::If { offset, .. }
        | Statement::Switch { offset, .. }
        | Statement::With { offset, .. }
        | Statement::While { offset, .. }
        | Statement::DoWhile { offset, .. }
        | Statement::For { offset, .. }
        | Statement::ForIn { offset, .. }
        | Statement::ForOf { offset, .. }
        | Statement::ForInExpr { offset, .. }
        | Statement::Labeled { offset, .. }
        | Statement::Class { offset, .. }
        | Statement::ParameterDefault { offset, .. }
        | Statement::ParameterPattern { offset, .. } => Some(*offset),
        Statement::Return(_)
        | Statement::Throw(_)
        | Statement::Break(_)
        | Statement::Continue(_)
        | Statement::Block(_)
        | Statement::Expression(_) => None,
    }
}

/// A `break`/`continue` aimed at a label this loop carries is aimed at the loop
/// itself, so it is read as the unlabeled form.
fn own_loop_completion(labels: &[String], completion: Completion) -> Completion {
    match completion {
        Completion::Continue(Some(label), carried) if labels.contains(&label) => {
            Completion::Continue(None, carried)
        }
        Completion::Break(Some(label), carried) if labels.contains(&label) => {
            Completion::Break(None, carried)
        }
        other => other,
    }
}

/// The value a loop takes from a `break` or `continue` that ends an iteration: a
/// carried value replaces the loop's value, and an empty one leaves it as it is
/// (ECMA-262 14.7.1.2 `LoopEvaluation`, through `UpdateEmpty`).
fn take_carried(value: &mut JsValue, carried: Option<JsValue>) {
    if let Some(carried) = carried {
        *value = carried;
    }
}

/// `UpdateEmpty(completion, value)` for a `break` or `continue` (ECMA-262 6.2.4): an
/// empty value takes `value`. Any other completion is unchanged.
fn update_empty(completion: Completion, value: &JsValue) -> Completion {
    match completion {
        Completion::Break(label, None) => Completion::Break(label, Some(value.clone())),
        Completion::Continue(label, None) => Completion::Continue(label, Some(value.clone())),
        other => other,
    }
}

/// The name a function or class takes from the binding `name` it is bound to.
/// The hidden binding of an anonymous default export is `"default"` (ECMA-262 16.2.3.7).
fn binding_function_name(name: &str) -> &str {
    if name == crate::module::DEFAULT_BINDING {
        "default"
    } else {
        name
    }
}
