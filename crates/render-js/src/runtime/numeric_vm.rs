//! A bounded bytecode tier for ordinary, side-effect-free scalar functions.
//!
//! Unsupported syntax or argument types stay on the AST evaluator. No operation
//! in this tier invokes host code, allocates a JS object, or reads an outer
//! environment; the registers and operand stack therefore contain no GC roots.
//! Exact interpreter step accounting bounds the VM; budget exhaustion returns
//! the same source-positioned resource error without replaying the loop.
use super::JsRuntime;
use super::convert::uint32_of_number;
use super::eval::statement_offset;
use super::types::{CallFrame, UserFunction};
use crate::parser::{
    BinaryOp, BindingTarget, Expr, FunctionKind, Statement, UnaryOp, VariableKind,
};
use crate::{JsError, JsValue};
use std::collections::BTreeMap;

const MAX_CODE: usize = 4096;
const MAX_LOCALS: usize = 256;
const MAX_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug)]
enum Scalar {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
}

impl Scalar {
    fn from_js(value: &JsValue) -> Option<Self> {
        match value {
            JsValue::Undefined => Some(Self::Undefined),
            JsValue::Null => Some(Self::Null),
            JsValue::Boolean(value) => Some(Self::Boolean(*value)),
            JsValue::Number(value) => Some(Self::Number(*value)),
            _ => None,
        }
    }

    fn into_js(self) -> JsValue {
        match self {
            Self::Undefined => JsValue::Undefined,
            Self::Null => JsValue::Null,
            Self::Boolean(value) => JsValue::Boolean(value),
            Self::Number(value) => JsValue::Number(value),
        }
    }

    fn number(self) -> f64 {
        match self {
            Self::Undefined => f64::NAN,
            Self::Null => 0.0,
            Self::Boolean(value) => f64::from(u8::from(value)),
            Self::Number(value) => value,
        }
    }

    fn truthy(self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Boolean(value) => value,
            Self::Number(value) => value != 0.0 && !value.is_nan(),
        }
    }

    fn nullish(self) -> bool {
        matches!(self, Self::Undefined | Self::Null)
    }

    fn strict_eq(self, other: Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) | (Self::Null, Self::Null) => true,
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            _ => false,
        }
    }

    fn loose_eq(self, other: Self) -> bool {
        if self.nullish() || other.nullish() {
            self.nullish() && other.nullish()
        } else {
            self.number() == other.number()
        }
    }

    fn unary(self, operator: UnaryOp) -> Self {
        match operator {
            UnaryOp::Not => Self::Boolean(!self.truthy()),
            UnaryOp::Plus => Self::Number(self.number()),
            UnaryOp::Minus => Self::Number(-self.number()),
            UnaryOp::BitwiseNot => Self::Number(f64::from(!self.int32())),
            UnaryOp::Void => Self::Undefined,
            _ => unreachable!("compiler only emits scalar unary operators"),
        }
    }

    #[allow(clippy::cast_possible_wrap)]
    fn int32(self) -> i32 {
        uint32_of_number(self.number()) as i32
    }

    fn binary(self, operator: BinaryOp, other: Self) -> Self {
        let a = self.number();
        let b = other.number();
        match operator {
            BinaryOp::Add => Self::Number(a + b),
            BinaryOp::Subtract => Self::Number(a - b),
            BinaryOp::Multiply => Self::Number(a * b),
            BinaryOp::Divide => Self::Number(a / b),
            BinaryOp::Remainder => Self::Number(a % b),
            BinaryOp::Less => Self::Boolean(a < b),
            BinaryOp::LessEqual => Self::Boolean(a <= b),
            BinaryOp::Greater => Self::Boolean(a > b),
            BinaryOp::GreaterEqual => Self::Boolean(a >= b),
            BinaryOp::StrictEqual => Self::Boolean(self.strict_eq(other)),
            BinaryOp::StrictNotEqual => Self::Boolean(!self.strict_eq(other)),
            BinaryOp::Equal => Self::Boolean(self.loose_eq(other)),
            BinaryOp::NotEqual => Self::Boolean(!self.loose_eq(other)),
            BinaryOp::BitwiseAnd => Self::Number(f64::from(self.int32() & other.int32())),
            BinaryOp::BitwiseOr => Self::Number(f64::from(self.int32() | other.int32())),
            BinaryOp::BitwiseXor => Self::Number(f64::from(self.int32() ^ other.int32())),
            BinaryOp::LeftShift => {
                Self::Number(f64::from(self.int32().wrapping_shl(uint32_of_number(b))))
            }
            BinaryOp::RightShift => {
                Self::Number(f64::from(self.int32().wrapping_shr(uint32_of_number(b))))
            }
            BinaryOp::UnsignedRightShift => Self::Number(f64::from(
                uint32_of_number(a).wrapping_shr(uint32_of_number(b)),
            )),
            _ => unreachable!("compiler only emits scalar binary operators"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    // Exact charges mirror evaluate_statement/evaluate/loop iteration. Keep
    // statement offsets even when the next instruction is a branch.
    Step(Option<usize>),
    Constant(Scalar),
    Load(u16),
    Store(u16),
    Pop,
    Dup,
    Unary(UnaryOp),
    Binary(BinaryOp),
    Update(u16, BinaryOp, bool),
    Jump(usize),
    JumpFalse(usize),
    JumpTrue(usize),
    JumpNotNullish(usize),
    Return,
}

#[derive(Clone, Debug)]
pub(super) struct Program {
    code: Vec<Op>,
    locals: usize,
    parameters: usize,
}

struct Execution {
    value: JsValue,
    remaining: usize,
    offset: usize,
}

enum RunResult {
    Complete(Execution),
    Exhausted(usize),
}

impl Program {
    fn compile(function: &UserFunction) -> Option<Self> {
        if !function.simple_parameters
            || function.kind != FunctionKind::Normal
            || function.class.is_some()
            || function.uses_arguments
            || function.has_disposables
        {
            return None;
        }
        let plan = function.activation.as_ref()?;
        if !plan.lexical.is_empty() || !plan.functions.is_empty() {
            return None;
        }
        let mut compiler = Compiler {
            code: Vec::new(),
            slots: BTreeMap::new(),
        };
        for parameter in &*function.parameters {
            if compiler.slots.contains_key(parameter.as_ref()) {
                return None;
            }
            compiler.add_slot(parameter)?;
        }
        for name in &plan.vars {
            compiler.add_slot(name)?;
        }
        for statement in &function.body {
            compiler.statement(statement, 0)?;
        }
        compiler.emit(Op::Constant(Scalar::Undefined))?;
        compiler.emit(Op::Return)?;
        Some(Self {
            code: compiler.code,
            locals: compiler.slots.len(),
            parameters: function.parameters.len(),
        })
    }

    fn frame(&self, arguments: &[JsValue]) -> Option<Vec<Scalar>> {
        // Check and bind all formal values before entering the VM. No object
        // can reach a scalar frame; an unsupported call stays entirely on AST.
        let mut values = Vec::with_capacity(self.locals + 16);
        for index in 0..self.parameters {
            values.push(Scalar::from_js(
                arguments.get(index).unwrap_or(&JsValue::Undefined),
            )?);
        }
        values.resize(self.locals, Scalar::Undefined);
        Some(values)
    }

    fn run(&self, mut values: Vec<Scalar>, mut remaining: usize, mut offset: usize) -> RunResult {
        let mut pc = 0;
        loop {
            let op = self.code[pc];
            pc += 1;
            match op {
                Op::Step(statement) => {
                    if let Some(statement) = statement {
                        offset = statement;
                    }
                    let Some(next) = remaining.checked_sub(1) else {
                        return RunResult::Exhausted(offset);
                    };
                    remaining = next;
                }
                Op::Constant(value) => values.push(value),
                Op::Load(slot) => values.push(values[usize::from(slot)]),
                Op::Store(slot) => {
                    values[usize::from(slot)] = *values.last().expect("compiled operand");
                }
                Op::Pop => {
                    values.pop();
                }
                Op::Dup => values.push(*values.last().expect("compiled operand")),
                Op::Unary(operator) => {
                    let top = values.last_mut().expect("compiled operand");
                    *top = top.unary(operator);
                }
                Op::Binary(operator) => {
                    let right = values.pop().expect("compiled operand");
                    let left = values.last_mut().expect("compiled operand");
                    *left = left.binary(operator, right);
                }
                Op::Update(slot, operator, prefix) => {
                    let local = &mut values[usize::from(slot)];
                    let previous = Scalar::Number(local.number());
                    let next = previous.binary(operator, Scalar::Number(1.0));
                    *local = next;
                    values.push(if prefix { next } else { previous });
                }
                Op::Jump(target) => pc = target,
                Op::JumpFalse(target) => {
                    if !values.pop().expect("compiled operand").truthy() {
                        pc = target;
                    }
                }
                Op::JumpTrue(target) => {
                    if values.pop().expect("compiled operand").truthy() {
                        pc = target;
                    }
                }
                Op::JumpNotNullish(target) => {
                    if !values.pop().expect("compiled operand").nullish() {
                        pc = target;
                    }
                }
                Op::Return => {
                    return RunResult::Complete(Execution {
                        value: values.pop().expect("compiled return").into_js(),
                        remaining,
                        offset,
                    });
                }
            }
        }
    }
}

struct Compiler<'a> {
    code: Vec<Op>,
    slots: BTreeMap<&'a str, u16>,
}

impl<'a> Compiler<'a> {
    fn add_slot(&mut self, name: &'a str) -> Option<()> {
        if !self.slots.contains_key(name) {
            if self.slots.len() == MAX_LOCALS {
                return None;
            }
            let slot = u16::try_from(self.slots.len()).ok()?;
            self.slots.insert(name, slot);
        }
        Some(())
    }

    fn emit(&mut self, op: Op) -> Option<usize> {
        let index = self.code.len();
        if index == MAX_CODE {
            return None;
        }
        self.code.push(op);
        Some(index)
    }

    fn patch(&mut self, index: usize) {
        let target = self.code.len();
        self.code[index] = match self.code[index] {
            Op::Jump(_) => Op::Jump(target),
            Op::JumpFalse(_) => Op::JumpFalse(target),
            Op::JumpTrue(_) => Op::JumpTrue(target),
            Op::JumpNotNullish(_) => Op::JumpNotNullish(target),
            _ => unreachable!("only jumps are patched"),
        };
    }

    fn slot(&self, target: &Expr) -> Option<u16> {
        match target {
            Expr::Identifier(name) => self.slots.get(name.as_str()).copied(),
            _ => None,
        }
    }

    fn initializer(&mut self, name: &str, value: Option<&Expr>, depth: usize) -> Option<()> {
        let slot = *self.slots.get(name)?;
        if let Some(value) = value {
            self.expression(value, depth)?;
            self.emit(Op::Store(slot))?;
            self.emit(Op::Pop)?;
        }
        Some(())
    }

    fn statement(&mut self, statement: &Statement, depth: usize) -> Option<()> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let depth = depth + 1;
        self.emit(Op::Step(statement_offset(statement)))?;
        match statement {
            Statement::Variable {
                kind: VariableKind::Var,
                name,
                value,
                ..
            } => self.initializer(name, value.as_ref(), depth)?,
            Statement::VariableList {
                kind: VariableKind::Var,
                declarations,
                ..
            } => {
                for (target, value) in declarations {
                    let BindingTarget::Name(name) = target else {
                        return None;
                    };
                    self.initializer(name, value.as_ref(), depth)?;
                }
            }
            Statement::Expression(expression) => {
                self.expression(expression, depth)?;
                self.emit(Op::Pop)?;
            }
            Statement::Return(value) => {
                if let Some(value) = value {
                    self.expression(value, depth)?;
                } else {
                    self.emit(Op::Constant(Scalar::Undefined))?;
                }
                self.emit(Op::Return)?;
            }
            Statement::Block(body) => {
                for statement in body {
                    self.statement(statement, depth)?;
                }
            }
            Statement::If {
                condition,
                consequent,
                alternate,
                ..
            } => {
                self.expression(condition, depth)?;
                let otherwise = self.emit(Op::JumpFalse(0))?;
                self.statement(consequent, depth)?;
                if let Some(alternate) = alternate {
                    let end = self.emit(Op::Jump(0))?;
                    self.patch(otherwise);
                    self.statement(alternate, depth)?;
                    self.patch(end);
                } else {
                    self.patch(otherwise);
                }
            }
            Statement::While {
                condition, body, ..
            } => {
                let start = self.emit(Op::Step(None))?;
                self.expression(condition, depth)?;
                let end = self.emit(Op::JumpFalse(0))?;
                self.statement(body, depth)?;
                self.emit(Op::Jump(start))?;
                self.patch(end);
            }
            Statement::DoWhile {
                condition, body, ..
            } => {
                let start = self.emit(Op::Step(None))?;
                self.statement(body, depth)?;
                self.expression(condition, depth)?;
                self.emit(Op::JumpTrue(start))?;
            }
            Statement::For {
                initializer,
                condition,
                update,
                body,
                ..
            } => {
                if let Some(initializer) = initializer {
                    self.statement(initializer, depth)?;
                }
                let start = self.emit(Op::Step(None))?;
                let end = if let Some(condition) = condition {
                    self.expression(condition, depth)?;
                    Some(self.emit(Op::JumpFalse(0))?)
                } else {
                    None
                };
                self.statement(body, depth)?;
                if let Some(update) = update {
                    self.expression(update, depth)?;
                    self.emit(Op::Pop)?;
                }
                self.emit(Op::Jump(start))?;
                if let Some(end) = end {
                    self.patch(end);
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn short_circuit(&mut self, operator: BinaryOp, right: &Expr, depth: usize) -> Option<()> {
        self.emit(Op::Dup)?;
        let end = self.emit(match operator {
            BinaryOp::LogicalAnd => Op::JumpFalse(0),
            BinaryOp::LogicalOr => Op::JumpTrue(0),
            BinaryOp::Nullish => Op::JumpNotNullish(0),
            _ => return None,
        })?;
        self.emit(Op::Pop)?;
        self.expression(right, depth)?;
        self.patch(end);
        Some(())
    }

    fn expression(&mut self, expression: &Expr, depth: usize) -> Option<()> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let depth = depth + 1;
        self.emit(Op::Step(None))?;
        match expression {
            Expr::Literal(value) => {
                self.emit(Op::Constant(Scalar::from_js(value)?))?;
            }
            Expr::Identifier(_) => {
                self.emit(Op::Load(self.slot(expression)?))?;
            }
            Expr::Unary {
                operator, operand, ..
            } if !matches!(operator, UnaryOp::Typeof | UnaryOp::Delete) => {
                self.expression(operand, depth)?;
                self.emit(Op::Unary(*operator))?;
            }
            Expr::Binary {
                operator,
                left,
                right,
                ..
            } => {
                self.expression(left, depth)?;
                if matches!(
                    operator,
                    BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::Nullish
                ) {
                    self.short_circuit(*operator, right, depth)?;
                } else {
                    if !scalar_binary(*operator) {
                        return None;
                    }
                    self.expression(right, depth)?;
                    self.emit(Op::Binary(*operator))?;
                }
            }
            Expr::Conditional {
                condition,
                consequent,
                alternate,
                ..
            } => {
                self.expression(condition, depth)?;
                let otherwise = self.emit(Op::JumpFalse(0))?;
                self.expression(consequent, depth)?;
                let end = self.emit(Op::Jump(0))?;
                self.patch(otherwise);
                self.expression(alternate, depth)?;
                self.patch(end);
            }
            Expr::Update {
                target,
                operator,
                prefix,
                ..
            } if matches!(operator, BinaryOp::Add | BinaryOp::Subtract) => {
                self.emit(Op::Update(self.slot(target)?, *operator, *prefix))?;
            }
            Expr::Assignment {
                target,
                value,
                parenthesized_target,
                ..
            } => {
                let slot = self.slot(target)?;
                // Match the evaluator's x = x + rhs fast path: the binary and
                // left identifier aren't separately evaluated/charged.
                if !parenthesized_target
                    && let Expr::Binary {
                        operator: BinaryOp::Add,
                        left,
                        right,
                        ..
                    } = value.as_ref()
                    && self.slot(left) == Some(slot)
                {
                    self.emit(Op::Load(slot))?;
                    self.expression(right, depth)?;
                    self.emit(Op::Binary(BinaryOp::Add))?;
                } else {
                    self.expression(value, depth)?;
                }
                self.emit(Op::Store(slot))?;
            }
            Expr::CompoundAssignment {
                target,
                operator,
                value,
                ..
            } if scalar_binary(*operator) => {
                let slot = self.slot(target)?;
                self.emit(Op::Load(slot))?;
                self.expression(value, depth)?;
                self.emit(Op::Binary(*operator))?;
                self.emit(Op::Store(slot))?;
            }
            Expr::Sequence(expressions) => {
                let (last, prefix) = expressions.split_last()?;
                for expression in prefix {
                    self.expression(expression, depth)?;
                    self.emit(Op::Pop)?;
                }
                self.expression(last, depth)?;
            }
            _ => return None,
        }
        Some(())
    }
}

fn scalar_binary(operator: BinaryOp) -> bool {
    matches!(
        operator,
        BinaryOp::Add
            | BinaryOp::Subtract
            | BinaryOp::Multiply
            | BinaryOp::Divide
            | BinaryOp::Remainder
            | BinaryOp::Less
            | BinaryOp::LessEqual
            | BinaryOp::Greater
            | BinaryOp::GreaterEqual
            | BinaryOp::StrictEqual
            | BinaryOp::StrictNotEqual
            | BinaryOp::Equal
            | BinaryOp::NotEqual
            | BinaryOp::BitwiseAnd
            | BinaryOp::BitwiseOr
            | BinaryOp::BitwiseXor
            | BinaryOp::LeftShift
            | BinaryOp::RightShift
            | BinaryOp::UnsignedRightShift
    )
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Stats {
    pub(super) eligible: usize,
    pub(super) executed: usize,
    pub(super) fallback: usize,
    pub(super) steps: usize,
}

impl JsRuntime {
    /// Execute an already proved scalar call before building an AST scope.
    /// Caller has performed the ordinary receiver conversion (including any
    /// sloppy primitive-this boxing) and entered the normal call-depth/realm
    /// path. The compiler accepts no expression that can observe a language
    /// environment, class context, arguments object, or captured scope.
    pub(super) fn try_numeric_bytecode_call(
        &mut self,
        function: &UserFunction,
        index: usize,
        arguments: &[JsValue],
    ) -> Option<Result<JsValue, JsError>> {
        if !self.numeric_vm_enabled || !self.pending_loop_labels.is_empty() {
            return None;
        }
        let program = function
            .numeric_vm
            .get_or_init(|| Program::compile(function));
        let Some(program) = program else {
            if self.numeric_vm_stats_enabled {
                self.numeric_vm_stats.fallback += 1;
            }
            return None;
        };
        if self.numeric_vm_stats_enabled {
            self.numeric_vm_stats.eligible += 1;
        }
        let Some(frame) = program.frame(arguments) else {
            if self.numeric_vm_stats_enabled {
                self.numeric_vm_stats.fallback += 1;
            }
            return None;
        };
        // Preserve the ordinary symbolic frame and exact budget/offset; no GC,
        // callback, or JS allocation can run while the scalar frame is active.
        self.call_stack.push(CallFrame::Function(index));
        let output = match program.run(frame, self.steps_remaining, self.last_statement_offset) {
            RunResult::Complete(result) => {
                if self.numeric_vm_stats_enabled {
                    self.numeric_vm_stats.executed += 1;
                    self.numeric_vm_stats.steps += self.steps_remaining - result.remaining;
                }
                self.steps_remaining = result.remaining;
                self.last_statement_offset = result.offset;
                Ok(result.value)
            }
            RunResult::Exhausted(offset) => {
                if self.numeric_vm_stats_enabled {
                    self.numeric_vm_stats.executed += 1;
                    self.numeric_vm_stats.steps += self.steps_remaining;
                }
                self.steps_remaining = 0;
                self.last_statement_offset = offset;
                self.consume_step().map(|()| JsValue::Undefined)
            }
        };
        self.call_stack.pop();
        Some(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RuntimeLimits;
    use render_html::parse_document;

    struct ResultRecord {
        value: Result<String, JsError>,
        steps: usize,
        offset: usize,
        stats: Stats,
        heap_objects: usize,
        call_scopes: usize,
        scope_chains: usize,
        active_calls: usize,
        stack_frames: usize,
    }

    fn run(source: &str, enabled: bool, budget: Option<usize>) -> ResultRecord {
        let source = source.to_owned();
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                let mut dom = parse_document("<!doctype html><p>test</p>").dom;
                let mut runtime = JsRuntime::new(&dom);
                runtime.numeric_vm_enabled = enabled;
                runtime.numeric_vm_stats_enabled = true;
                runtime.execute(&mut dom, "0;").expect("prelude");
                // Isolate the AST call-record allocation signal from prelude
                // reuse; clearing empty pools changes no JavaScript behavior.
                runtime.call_environment_pool.clear();
                runtime.environment_pool.clear();
                if let Some(budget) = budget {
                    runtime.limits = RuntimeLimits {
                        max_execution_steps: budget,
                        ..runtime.limits
                    };
                }
                let value = runtime
                    .execute(&mut dom, &source)
                    .map(|outcome| outcome.value.to_js_string().to_lossy());
                ResultRecord {
                    value,
                    steps: runtime.steps_consumed(),
                    offset: runtime.last_statement_offset,
                    stats: runtime.numeric_vm_stats,
                    heap_objects: runtime.realm.object_count(),
                    call_scopes: runtime.call_environment_pool.len(),
                    scope_chains: runtime.environment_pool.len(),
                    active_calls: runtime.calls_active,
                    stack_frames: runtime.call_stack.len(),
                }
            })
            .unwrap()
            .join()
            .unwrap()
    }

    fn parity(source: &str, expected: &str) -> Stats {
        let ast = run(source, false, None);
        let vm = run(source, true, None);
        assert_eq!(ast.value.unwrap(), expected, "AST fixture: {source}");
        assert_eq!(vm.value.unwrap(), expected, "VM fixture: {source}");
        assert_eq!(vm.steps, ast.steps, "step parity: {source}");
        assert_eq!(vm.offset, ast.offset, "statement offset parity: {source}");
        assert_eq!(vm.active_calls, ast.active_calls, "call depth parity");
        assert_eq!(vm.stack_frames, ast.stack_frames, "call stack parity");
        vm.stats
    }

    #[test]
    fn proved_scalar_call_skips_ast_call_record_and_scope_chain() {
        let source = "function pure(a){var x=a+1;return x;} pure(3);";
        let ast = run(source, false, None);
        let vm = run(source, true, None);
        assert_eq!(ast.value.unwrap(), "4");
        assert_eq!(vm.value.unwrap(), "4");
        assert_eq!(ast.steps, vm.steps);
        assert_eq!(ast.heap_objects, vm.heap_objects);
        assert_eq!(vm.stats.executed, 1);
        assert_eq!((ast.call_scopes, ast.scope_chains), (1, 1));
        assert_eq!((vm.call_scopes, vm.scope_chains), (0, 0));
        assert_eq!((vm.active_calls, vm.stack_frames), (0, 0));
    }

    #[test]
    fn receiver_conversion_bound_arrow_and_constructor_calls_match_ast() {
        let source = r"
            function add(a) { var n = a + 1; return n; }
            var strict = (function () {
                'use strict';
                return function (a) { return a * 2; };
            })();
            var arrow = (a) => a - 1;
            var bound = add.bind(7, 4);
            var obj = new add(8);
            [add.call(7, 1), add.apply(false, [2]), strict.call('x', 3),
                arrow.call(9, 5), bound(), obj instanceof add,
                add(1, {extra: 'value'})].join('|');
        ";
        let ast = run(source, false, None);
        let vm = run(source, true, None);
        assert_eq!(ast.value.unwrap(), "2|3|6|4|5|true|2");
        assert_eq!(vm.value.unwrap(), "2|3|6|4|5|true|2");
        assert_eq!(ast.steps, vm.steps);
        assert_eq!(ast.offset, vm.offset);
        // Sloppy primitive receiver boxing, constructors and extra object
        // arguments must still follow the normal allocation/rooting path.
        assert_eq!(ast.heap_objects, vm.heap_objects);
        assert!(vm.stats.executed >= 7);
        assert_eq!((vm.active_calls, vm.stack_frames), (0, 0));
    }

    #[test]
    fn resource_error_in_nested_scalar_call_unwinds_like_ast() {
        let source = "function inner(n){var i=0;while(i<n){i++;}return i;} function outer(){return inner(200);} outer();";
        let ast = run(source, false, Some(57));
        let vm = run(source, true, Some(57));
        let ast_error = ast.value.unwrap_err();
        let vm_error = vm.value.unwrap_err();
        assert_eq!(ast_error.to_string(), vm_error.to_string());
        assert_eq!(ast_error.offset(), vm_error.offset());
        assert_eq!(ast.steps, vm.steps);
        assert_eq!(ast.offset, vm.offset);
        assert_eq!((ast.active_calls, ast.stack_frames), (0, 0));
        assert_eq!((vm.active_calls, vm.stack_frames), (0, 0));
        assert_eq!(vm.stats.executed, 1);
    }

    #[test]
    fn loops_and_branching_preserve_exact_budget() {
        let stats = parity(
            r"
            function calculate(n) {
                var acc = 1, i;
                for (i = 0; i < n; i++) {
                    if (i & 1) { acc += i; } else { acc = acc + i * 2; }
                }
                while (i > 0) { --i; acc -= 1; }
                do { acc++; } while (acc < 10);
                return acc;
            }
            calculate(8);
        ",
            "34",
        );
        assert_eq!(stats.executed, 1);
        assert!(stats.steps > 100);
    }

    #[test]
    fn primitive_coercion_signed_zero_nan_and_short_circuit() {
        let stats = parity(
            r"
            function check(a, b, c, d) {
                var x = a == b ? 1 : 0;
                x += (a === b ? 100 : 0);
                x += (c == 1 ? 2 : 0);
                x += (d || 4);
                x += (a ?? 8);
                x += (false && (x = 999)) ? 999 : 0;
                x += (true || (x = 999)) ? 16 : 0;
                x += ((1 / -0 < 0) && (0 / 0 !== 0 / 0)) ? 32 : 0;
                x += (void 0 == null) ? 64 : 0;
                x += ((-1 >>> 31) + (-8 >> 2) + (1 << 33) + (~0));
                return x;
            }
            check(null, undefined, true, 0);
        ",
            "127",
        );
        assert_eq!(stats.executed, 1);
    }

    #[test]
    fn hoisted_vars_duplicate_parameters_and_unsupported_calls_fall_back() {
        let stats = parity(
            r"
            function local(a) { var old = x; var a; var x = a; return old == null ? ++x : 0; }
            function duplicated(a, a) { return a + 1; }
            function mutate(a) { return a + 1; }
            var invoked = 0;
            var object = { valueOf: function () { invoked++; return 2; } };
            [local(4), duplicated(1, 2), mutate(object), mutate('a'), mutate(3), invoked].join('|');
        ",
            "5|3|3|a1|4|1",
        );
        assert!(stats.executed >= 2);
        assert!(stats.fallback >= 4);
    }

    #[test]
    fn lexical_closures_arguments_and_effects_stay_on_ast() {
        let stats = parity(
            r"
            var captured = 2;
            function outer(n) { return n + captured; }
            function lexical(n) { let a = n; return a + 1; }
            function mapped(a) { a++; return arguments[0]; }
            function property(o) { return o.value; }
            function nested(a) { return () => a; }
            function defaults(n = 4) { return n + 1; }
            [outer(3), lexical(3), mapped(3), property({value:7}), nested(8)(), defaults()].join('|');
        ",
            "5|4|4|7|8|5",
        );
        assert_eq!(stats.executed, 0);
        assert!(stats.fallback >= 6);
    }

    #[test]
    fn resource_error_and_remaining_budget_match_ast() {
        let source = "function f(n) { var i = 0; while(i < n) { i++; } return i; } f(200);";
        let ast = run(source, false, Some(57));
        let vm = run(source, true, Some(57));
        let ast_error = ast.value.unwrap_err();
        let vm_error = vm.value.unwrap_err();
        assert_eq!(ast_error.to_string(), vm_error.to_string());
        assert_eq!(ast_error.offset(), vm_error.offset());
        assert_eq!(ast.steps, vm.steps);
        assert_eq!(ast.offset, vm.offset);
        assert_eq!(vm.stats.executed, 1);
        assert_eq!(vm.stats.eligible, 1);
        assert_eq!(vm.stats.fallback, 0);
    }
}
