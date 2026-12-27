//! A bounded bytecode tier for ordinary, side-effect-free scalar functions.
//! Lexical slots are compiled only when every access is definitely initialized
//! and every write is mutable. Ambiguous TDZ/const/control paths stay on AST;
//! each block/loop declaration writes its own slot on every dynamic entry.
//!
//! Read-only ordinary object parameters may supply scalar own data fields
//! after a complete side-effect-free preflight; no object enters the frame.
//! Mutations, escapes, getters, proxies and missing/inherited fields fall back.
//! Unsupported syntax or argument types stay on the AST evaluator. No operation
//! in this tier invokes host code, allocates a JS object, or reads an outer
//! environment; the registers and operand stack therefore contain no GC roots.
//! Pure basic blocks charge exact interpreter steps once, with compressed
//! statement-offset checkpoints; tracing uses the precise AST evaluator.
//! Budget exhaustion returns
//! the same source-positioned resource error without replaying the loop.
mod number;

use self::number::NumberProof;
use super::JsRuntime;
use super::convert::uint32_of_number;
use super::eval::statement_offset;
use super::types::{CallFrame, UserFunction};
use crate::parser::{
    BinaryOp, BindingTarget, Expr, FunctionKind, Statement, UnaryOp, VariableKind,
};
use crate::value::{ObjectHost, Realm};
use crate::{JsError, JsValue};
use std::collections::BTreeMap;

const MAX_CODE: usize = 4096;
const MAX_LOCALS: usize = 256;
const MAX_DEPTH: usize = 64;

// Disable-only process-wide diagnostics for attributable tier measurements.
// Defaults are the full safe compiler; no flag enables an unsupported path.
// Read once at first compilation, not in the hot instruction dispatch.
fn fusion_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RENDER_JS_NO_FUSION").is_none())
}

fn number_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RENDER_JS_NO_NUMBER").is_none())
}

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

/// Compact executable instructions: constants and control targets use bounded
/// indices. Unlike the compiler's raw `Op` stream, there are no per-node `Step`
/// dispatches or embedded `usize` offsets in the hot instruction array.
#[derive(Clone, Copy, Debug)]
enum Instruction {
    Constant(u16),
    Load(u16),
    Store(u16),
    StorePop(u16),
    Pop,
    Dup,
    Unary(UnaryOp),
    Binary(BinaryOp),
    BinaryConst(u16, BinaryOp),
    BinaryLocal(u16, BinaryOp),
    LocalConst(u16, u16, BinaryOp),
    ConstLocal(u16, u16, BinaryOp),
    LocalLocal(u16, u16, BinaryOp),
    Update(u16, BinaryOp, bool),
    Jump(u16),
    JumpFalse(u16),
    JumpTrue(u16),
    JumpNotNullish(u16),
    Return,
}

#[derive(Clone, Copy, Debug)]
struct StepMarker {
    /// Zero-based charge index; offset changes before that charge, including
    /// when it is the failing charge.
    step: u16,
    offset: usize,
}

#[derive(Clone, Copy, Debug)]
struct Block {
    begin: u16,
    end: u16,
    charges: u16,
    first_marker: u16,
    end_marker: u16,
}

#[derive(Clone, Debug)]
struct CompactCode {
    instructions: Box<[Instruction]>,
    blocks: Box<[Block]>,
    constants: Box<[Scalar]>,
    markers: Box<[StepMarker]>,
    fused_operations: u16,
}

impl CompactCode {
    /// Split at every jump target and every control transfer. The emitted
    /// instruction allowlist is intentionally exhaustive: every operation is
    /// total scalar arithmetic, a private local/stack operation, or control
    /// flow. There are no dynamic errors, JS allocations, callbacks, object
    /// effects or externally observable intermediate states inside a block.
    /// Any future fallible/effectful opcode must use precise execution or AST,
    /// not be admitted to this block charging scheme by default.
    fn compile(ops: &[Op], fuse: bool) -> Option<Self> {
        let mut starts = vec![false; ops.len()];
        *starts.first_mut()? = true;
        for (index, op) in ops.iter().copied().enumerate() {
            let target = match op {
                Op::Jump(target)
                | Op::JumpFalse(target)
                | Op::JumpTrue(target)
                | Op::JumpNotNullish(target) => Some(target),
                _ => None,
            };
            if let Some(target) = target {
                *starts.get_mut(target)? = true;
            }
            if (target.is_some() || matches!(op, Op::Return))
                && let Some(next) = starts.get_mut(index + 1)
            {
                *next = true;
            }
        }
        let starts: Vec<usize> = starts
            .iter()
            .enumerate()
            .filter_map(|(index, start)| start.then_some(index))
            .collect();
        let mut targets = vec![None; ops.len()];
        for (block, start) in starts.iter().copied().enumerate() {
            targets[start] = Some(u16::try_from(block).ok()?);
        }
        let target = |index| targets.get(index).copied().flatten();
        let mut instructions = Vec::new();
        let mut blocks = Vec::with_capacity(starts.len());
        let mut constants = Vec::new();
        let mut markers = Vec::new();
        let mut nonstep_count = 0u16;
        for (index, start) in starts.iter().copied().enumerate() {
            let end = starts.get(index + 1).copied().unwrap_or(ops.len());
            let begin = u16::try_from(instructions.len()).ok()?;
            let first_marker = u16::try_from(markers.len()).ok()?;
            let mut charges = 0u16;
            for op in ops.get(start..end)?.iter().copied() {
                let instruction = match op {
                    Op::Step(offset) => {
                        if let Some(offset) = offset {
                            markers.push(StepMarker {
                                step: charges,
                                offset,
                            });
                        }
                        charges = charges.checked_add(1)?;
                        continue;
                    }
                    Op::Constant(value) => {
                        let slot = u16::try_from(constants.len()).ok()?;
                        constants.push(value);
                        Instruction::Constant(slot)
                    }
                    Op::Load(slot) => Instruction::Load(slot),
                    Op::Store(slot) => Instruction::Store(slot),
                    Op::Pop => Instruction::Pop,
                    Op::Dup => Instruction::Dup,
                    Op::Unary(op) => Instruction::Unary(op),
                    Op::Binary(op) => Instruction::Binary(op),
                    Op::Update(slot, op, prefix) => Instruction::Update(slot, op, prefix),
                    Op::Jump(pc) => Instruction::Jump(target(pc)?),
                    Op::JumpFalse(pc) => Instruction::JumpFalse(target(pc)?),
                    Op::JumpTrue(pc) => Instruction::JumpTrue(target(pc)?),
                    Op::JumpNotNullish(pc) => Instruction::JumpNotNullish(target(pc)?),
                    Op::Return => Instruction::Return,
                };
                nonstep_count = nonstep_count.checked_add(1)?;
                if fuse {
                    Self::emit(&mut instructions, usize::from(begin), instruction);
                } else {
                    instructions.push(instruction);
                }
            }
            blocks.push(Block {
                begin,
                end: u16::try_from(instructions.len()).ok()?,
                charges,
                first_marker,
                end_marker: u16::try_from(markers.len()).ok()?,
            });
        }
        let fused_operations =
            nonstep_count.checked_sub(u16::try_from(instructions.len()).ok()?)?;
        Some(Self {
            instructions: instructions.into_boxed_slice(),
            blocks: blocks.into_boxed_slice(),
            constants: constants.into_boxed_slice(),
            markers: markers.into_boxed_slice(),
            fused_operations,
        })
    }

    /// Fuse common register/constant operands with the scalar operation.
    /// The original AST charges/statement offsets were already recorded and
    /// are not changed by this purely private-stack rewrite. A jump can only
    /// target the beginning of a block: never fuse across that boundary.
    fn emit(code: &mut Vec<Instruction>, begin: usize, next: Instruction) {
        if let Instruction::Binary(operator) = next {
            let len = code.len();
            if len >= begin + 2 {
                let fused = match (code[len - 2], code[len - 1]) {
                    (Instruction::Load(left), Instruction::Load(right)) => {
                        Some(Instruction::LocalLocal(left, right, operator))
                    }
                    (Instruction::Load(left), Instruction::Constant(right)) => {
                        Some(Instruction::LocalConst(left, right, operator))
                    }
                    (Instruction::Constant(left), Instruction::Load(right)) => {
                        Some(Instruction::ConstLocal(left, right, operator))
                    }
                    _ => None,
                };
                if let Some(fused) = fused {
                    code.truncate(len - 2);
                    code.push(fused);
                    return;
                }
            }
            if len > begin {
                match code[len - 1] {
                    Instruction::Constant(right) => {
                        code[len - 1] = Instruction::BinaryConst(right, operator);
                        return;
                    }
                    Instruction::Load(right) => {
                        code[len - 1] = Instruction::BinaryLocal(right, operator);
                        return;
                    }
                    _ => {}
                }
            }
        }
        if matches!(next, Instruction::Pop)
            && code.len() > begin
            && let Some(last) = code.last_mut()
            && let Instruction::Store(slot) = *last
        {
            *last = Instruction::StorePop(slot);
            return;
        }
        code.push(next);
    }

    /// For a pure, total block, an exhausted budget is its only possible
    /// dynamic error. It is safe not to perform any private register/stack
    /// writes in that failed block. Locate the exact charge/statement offset
    /// the original per-op interpreter would reach, including offset updates
    /// on the *first unpayable* charge. No earlier dynamic error can be masked
    /// because fallible/effectful operations are not representable here.
    fn charge(
        &self,
        block: Block,
        remaining: usize,
        offset: usize,
    ) -> Result<(usize, usize), usize> {
        if let Some(next) = remaining.checked_sub(usize::from(block.charges)) {
            let last_offset = if block.first_marker == block.end_marker {
                offset
            } else {
                self.markers[usize::from(block.end_marker) - 1].offset
            };
            Ok((next, last_offset))
        } else {
            let markers =
                &self.markers[usize::from(block.first_marker)..usize::from(block.end_marker)];
            let failing_offset = markers
                .iter()
                .rev()
                .find(|marker| usize::from(marker.step) <= remaining)
                .map_or(offset, |marker| marker.offset);
            Err(failing_offset)
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Program {
    code: CompactCode,
    locals: usize,
    parameters: usize,
    property_plan: Option<Box<PropertyPlan>>,
    number: Option<Box<NumberProof>>,
}

/// A bounded set of scalar snapshots from read-only ordinary parameters.
/// The plan is shared with the compiled function, but values are acquired
/// anew for every call, so shape/descriptor/value changes cannot stale it.
#[derive(Clone, Debug)]
struct PropertySnapshot {
    parameter: u16,
    key: String,
    slot: u16,
}

#[derive(Clone, Debug)]
struct PropertyPlan {
    /// Grouped by parameter, preserving the exact per-call scalar value
    /// checks while reading each ordinary object record only once.
    fields: Vec<PropertySnapshot>,
}

/// Compile-time only, fixed-size bitsets (`MAX_LOCALS` = 256). The common
/// scalar-only compile does not allocate or scan a parameter-use vector.
#[derive(Default)]
struct ParameterUses {
    scalar: [u64; MAX_LOCALS.div_ceil(64)],
    object: [u64; MAX_LOCALS.div_ceil(64)],
}

impl ParameterUses {
    fn scalar(&mut self, slot: u16) -> Option<()> {
        let index = usize::from(slot);
        let (word, bit) = (index / 64, 1u64 << (index % 64));
        if self.object[word] & bit != 0 {
            return None;
        }
        self.scalar[word] |= bit;
        Some(())
    }

    fn object(&mut self, slot: u16) -> Option<()> {
        let index = usize::from(slot);
        let (word, bit) = (index / 64, 1u64 << (index % 64));
        if self.scalar[word] & bit != 0 {
            return None;
        }
        self.object[word] |= bit;
        Some(())
    }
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
            || function.parameters.len() > MAX_LOCALS
        {
            return None;
        }
        let plan = function.activation.as_ref()?;
        if !plan.functions.is_empty() {
            return None;
        }
        let mut compiler = Compiler {
            code: Vec::new(),
            scopes: vec![BTreeMap::new()],
            locals: 0,
            parameters: function.parameters.len(),
            parameter_uses: ParameterUses::default(),
            snapshots: Vec::new(),
        };
        for parameter in &*function.parameters {
            if compiler.local(parameter).is_some() {
                return None;
            }
            compiler.declare(parameter, VariableKind::Var)?;
        }
        for name in &plan.vars {
            compiler.declare(name, VariableKind::Var)?;
        }
        // Function lexical names are in TDZ from activation entry, even
        // when an outer binding has the same spelling.
        for (name, kind) in &plan.lexical {
            if !matches!(kind, VariableKind::Let | VariableKind::Const) {
                return None;
            }
            compiler.declare(name, *kind)?;
        }
        for statement in function.body.iter() {
            compiler.statement(statement, 0)?;
        }
        compiler.emit(Op::Constant(Scalar::Undefined))?;
        compiler.emit(Op::Return)?;
        let property_plan = (!compiler.snapshots.is_empty()).then(|| {
            compiler
                .snapshots
                .sort_unstable_by_key(|field| field.parameter);
            Box::new(PropertyPlan {
                fields: compiler.snapshots,
            })
        });
        let code = CompactCode::compile(&compiler.code, fusion_enabled())?;
        let number = if number_enabled() {
            NumberProof::compile(
                &code,
                compiler.locals,
                function.parameters.len(),
                property_plan.as_deref(),
            )
            .map(Box::new)
        } else {
            None
        };
        Some(Self {
            code,
            locals: compiler.locals,
            parameters: function.parameters.len(),
            property_plan,
            number,
        })
    }

    // Keep the proved scalar-only call path identical to P9.3: no realm
    // reference, object-kind checks, property-plan scans or extra allocation.
    fn frame(&self, arguments: &[JsValue]) -> Option<Vec<Scalar>> {
        let mut values = Vec::with_capacity(self.locals + 16);
        for index in 0..self.parameters {
            values.push(Scalar::from_js(
                arguments.get(index).unwrap_or(&JsValue::Undefined),
            )?);
        }
        values.resize(self.locals, Scalar::Undefined);
        Some(values)
    }

    // Keep guarded-field setup out of the scalar hot call path. Within this
    // path, read each receiver once and check its own data descriptors anew.
    #[inline(never)]
    fn guarded_frame(
        &self,
        plan: &PropertyPlan,
        realm: &Realm,
        arguments: &[JsValue],
    ) -> Option<Vec<Scalar>> {
        let mut values = Vec::with_capacity(self.locals + 16);
        values.resize(self.locals, Scalar::Undefined);
        let mut field_index = 0;
        for index in 0..self.parameters {
            let argument = arguments.get(index).unwrap_or(&JsValue::Undefined);
            if plan
                .fields
                .get(field_index)
                .is_none_or(|field| usize::from(field.parameter) != index)
            {
                values[index] = Scalar::from_js(argument)?;
                continue;
            }
            // Object formal slots are unobservable and remain scalar
            // undefined. A scalar snapshot group reads its receiver once.
            let JsValue::Object(object) = argument else {
                return None;
            };
            let record = realm.object(*object)?;
            if !matches!(&record.host, ObjectHost::Ordinary) {
                return None;
            }
            while let Some(field) = plan.fields.get(field_index)
                && usize::from(field.parameter) == index
            {
                // Never walk prototypes, invoke getters, coerce or mutate.
                let descriptor = record.own_property(&field.key)?;
                if descriptor.is_accessor() {
                    return None;
                }
                values[usize::from(field.slot)] = Scalar::from_js(&descriptor.value)?;
                field_index += 1;
            }
        }
        debug_assert_eq!(field_index, plan.fields.len());
        Some(values)
    }

    fn run(&self, mut values: Vec<Scalar>, mut remaining: usize, mut offset: usize) -> RunResult {
        let mut block_index = 0;
        loop {
            let block = self.code.blocks[block_index];
            match self.code.charge(block, remaining, offset) {
                Ok((next, last_offset)) => {
                    remaining = next;
                    offset = last_offset;
                }
                Err(failing_offset) => return RunResult::Exhausted(failing_offset),
            }
            // A control transfer is the final instruction of its block.
            // Branch fallthrough proceeds to the next block, whose charges
            // have not been paid yet; untaken branches are never precharged.
            let mut next_block = block_index + 1;
            for instruction in
                &self.code.instructions[usize::from(block.begin)..usize::from(block.end)]
            {
                match *instruction {
                    Instruction::Constant(slot) => {
                        values.push(self.code.constants[usize::from(slot)]);
                    }
                    Instruction::Load(slot) => values.push(values[usize::from(slot)]),
                    Instruction::Store(slot) => {
                        values[usize::from(slot)] = *values.last().expect("compiled operand");
                    }
                    Instruction::StorePop(slot) => {
                        let value = values.pop().expect("compiled operand");
                        values[usize::from(slot)] = value;
                    }
                    Instruction::Pop => {
                        values.pop();
                    }
                    Instruction::Dup => values.push(*values.last().expect("compiled operand")),
                    Instruction::Unary(operator) => {
                        let top = values.last_mut().expect("compiled operand");
                        *top = top.unary(operator);
                    }
                    Instruction::Binary(operator) => {
                        let right = values.pop().expect("compiled operand");
                        let left = values.last_mut().expect("compiled operand");
                        *left = left.binary(operator, right);
                    }
                    Instruction::BinaryConst(right, operator) => {
                        let right = self.code.constants[usize::from(right)];
                        let left = values.last_mut().expect("compiled operand");
                        *left = left.binary(operator, right);
                    }
                    Instruction::BinaryLocal(right, operator) => {
                        let right = values[usize::from(right)];
                        let left = values.last_mut().expect("compiled operand");
                        *left = left.binary(operator, right);
                    }
                    Instruction::LocalConst(left, right, operator) => {
                        let left = values[usize::from(left)];
                        let right = self.code.constants[usize::from(right)];
                        values.push(left.binary(operator, right));
                    }
                    Instruction::ConstLocal(left, right, operator) => {
                        let left = self.code.constants[usize::from(left)];
                        let right = values[usize::from(right)];
                        values.push(left.binary(operator, right));
                    }
                    Instruction::LocalLocal(left, right, operator) => {
                        let left = values[usize::from(left)];
                        let right = values[usize::from(right)];
                        values.push(left.binary(operator, right));
                    }
                    Instruction::Update(slot, operator, prefix) => {
                        let local = &mut values[usize::from(slot)];
                        let previous = Scalar::Number(local.number());
                        let next = previous.binary(operator, Scalar::Number(1.0));
                        *local = next;
                        values.push(if prefix { next } else { previous });
                    }
                    Instruction::Jump(target) => next_block = usize::from(target),
                    Instruction::JumpFalse(target) => {
                        if !values.pop().expect("compiled operand").truthy() {
                            next_block = usize::from(target);
                        }
                    }
                    Instruction::JumpTrue(target) => {
                        if values.pop().expect("compiled operand").truthy() {
                            next_block = usize::from(target);
                        }
                    }
                    Instruction::JumpNotNullish(target) => {
                        if !values.pop().expect("compiled operand").nullish() {
                            next_block = usize::from(target);
                        }
                    }
                    Instruction::Return => {
                        return RunResult::Complete(Execution {
                            value: values.pop().expect("compiled return").into_js(),
                            remaining,
                            offset,
                        });
                    }
                }
            }
            block_index = next_block;
        }
    }
}

/// A compile-time lexical fact, not a runtime binding or GC root.
#[derive(Clone, Copy)]
struct Local {
    slot: u16,
    kind: VariableKind,
    initialized: bool,
}

struct Compiler<'a> {
    code: Vec<Op>,
    // Distinct slot indices even for shadowed names. A scope is compiled
    // once; its declaration bytecode initializes the slot at *each* entry.
    scopes: Vec<BTreeMap<&'a str, Local>>,
    locals: usize,
    parameters: usize,
    parameter_uses: ParameterUses,
    snapshots: Vec<PropertySnapshot>,
}

impl<'a> Compiler<'a> {
    fn declare(&mut self, name: &'a str, kind: VariableKind) -> Option<()> {
        if !matches!(
            kind,
            VariableKind::Var | VariableKind::Let | VariableKind::Const
        ) {
            return None;
        }
        let scope = self.scopes.last_mut()?;
        if let Some(previous) = scope.get(name) {
            // A hoisted var may share a parameter/var slot. Duplicate
            // lexicals or lexical/var conflicts must reach AST validation.
            return (kind == VariableKind::Var && previous.kind == VariableKind::Var).then_some(());
        }
        if self.locals == MAX_LOCALS {
            return None;
        }
        let slot = u16::try_from(self.locals).ok()?;
        self.locals += 1;
        scope.insert(
            name,
            Local {
                slot,
                kind,
                initialized: kind == VariableKind::Var,
            },
        );
        Some(())
    }

    fn local(&self, name: &str) -> Option<Local> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            .copied()
    }

    fn local_mut(&mut self, name: &str) -> Option<&mut Local> {
        self.scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.get_mut(name))
    }

    /// Predeclare lexical names in the immediate statement list (or a
    /// for-head). Forward references must not accidentally resolve outward.
    fn declare_lexicals(&mut self, statement: &'a Statement) -> Option<()> {
        match statement {
            Statement::Variable { kind, name, .. } if *kind != VariableKind::Var => {
                self.declare(name, *kind)?;
            }
            Statement::VariableList {
                kind, declarations, ..
            } if *kind != VariableKind::Var => {
                for (target, _) in declarations {
                    let BindingTarget::Name(name) = target else {
                        return None;
                    };
                    self.declare(name, *kind)?;
                }
            }
            _ => {}
        }
        Some(())
    }

    /// Lexical declarations only initialize in a statement list or for-head,
    /// never conditionally in an unbraced branch. This explicit restriction
    /// keeps definite initialization sound even for unusual parser ASTs.
    fn controlled_statement(&mut self, statement: &'a Statement, depth: usize) -> Option<()> {
        if matches!(statement,
            Statement::Variable { kind, .. } | Statement::VariableList { kind, .. }
                if *kind != VariableKind::Var)
        {
            return None;
        }
        self.statement(statement, depth)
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

    fn use_scalar(&mut self, slot: u16) -> Option<()> {
        if usize::from(slot) < self.parameters {
            self.parameter_uses.scalar(slot)?;
        }
        Some(())
    }

    fn property_slot(&mut self, target: &Expr, key: &str) -> Option<u16> {
        let Expr::Identifier(name) = target else {
            return None;
        };
        let local = self.local(name)?;
        // Only a direct, unmodified formal, never a shadow/temporary/outer
        // binding or nested member path. An object must not be used as a
        // scalar value (including object identity, alias, return or write).
        if !local.initialized || usize::from(local.slot) >= self.parameters {
            return None;
        }
        self.parameter_uses.object(local.slot)?;
        if let Some(field) = self
            .snapshots
            .iter()
            .find(|field| field.parameter == local.slot && field.key == key)
        {
            return Some(field.slot);
        }
        if self.locals == MAX_LOCALS {
            return None;
        }
        let slot = u16::try_from(self.locals).ok()?;
        self.locals += 1;
        self.snapshots.push(PropertySnapshot {
            parameter: local.slot,
            key: key.to_owned(),
            slot,
        });
        Some(slot)
    }

    fn slot(&mut self, target: &Expr) -> Option<u16> {
        let Expr::Identifier(name) = target else {
            return None;
        };
        let local = self.local(name)?;
        if !local.initialized {
            return None;
        }
        self.use_scalar(local.slot)?;
        Some(local.slot)
    }

    fn writable_slot(&mut self, target: &Expr) -> Option<u16> {
        let Expr::Identifier(name) = target else {
            return None;
        };
        let local = self.local(name)?;
        if !local.initialized || local.kind == VariableKind::Const {
            return None;
        }
        self.use_scalar(local.slot)?;
        Some(local.slot)
    }

    fn initializer(
        &mut self,
        kind: VariableKind,
        name: &str,
        value: Option<&Expr>,
        depth: usize,
    ) -> Option<()> {
        let local = self.local(name)?;
        if local.kind != kind {
            // For example, a var initializer resolving to a shadowing
            // lexical is left to the complete AST declaration semantics.
            return None;
        }
        if kind == VariableKind::Var {
            if let Some(value) = value {
                self.use_scalar(local.slot)?;
                self.expression(value, depth)?;
                self.emit(Op::Store(local.slot))?;
                self.emit(Op::Pop)?;
            }
            return Some(());
        }
        if local.initialized {
            return None;
        }
        // Compile RHS while the slot is still uninitialized. A self/forward
        // reference rejects this program even in an unreachable branch.
        if let Some(value) = value {
            self.expression(value, depth)?;
        } else if kind == VariableKind::Let {
            // `let name;` resets on every block/loop entry; unlike bare var,
            // it must not keep a value left by a previous iteration.
            self.emit(Op::Constant(Scalar::Undefined))?;
        } else {
            return None;
        }
        self.emit(Op::Store(local.slot))?;
        self.emit(Op::Pop)?;
        self.local_mut(name)?.initialized = true;
        Some(())
    }

    fn statement(&mut self, statement: &'a Statement, depth: usize) -> Option<()> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let depth = depth + 1;
        self.emit(Op::Step(statement_offset(statement)))?;
        match statement {
            Statement::Variable {
                kind, name, value, ..
            } if matches!(
                kind,
                VariableKind::Var | VariableKind::Let | VariableKind::Const
            ) =>
            {
                self.initializer(*kind, name, value.as_ref(), depth)?;
            }
            Statement::VariableList {
                kind, declarations, ..
            } if matches!(
                kind,
                VariableKind::Var | VariableKind::Let | VariableKind::Const
            ) =>
            {
                for (target, value) in declarations {
                    let BindingTarget::Name(name) = target else {
                        return None;
                    };
                    self.initializer(*kind, name, value.as_ref(), depth)?;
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
                self.scopes.push(BTreeMap::new());
                for statement in body {
                    self.declare_lexicals(statement)?;
                }
                for statement in body {
                    self.statement(statement, depth)?;
                }
                self.scopes.pop();
            }
            Statement::If {
                condition,
                consequent,
                alternate,
                ..
            } => {
                self.expression(condition, depth)?;
                let otherwise = self.emit(Op::JumpFalse(0))?;
                self.controlled_statement(consequent, depth)?;
                if let Some(alternate) = alternate {
                    let end = self.emit(Op::Jump(0))?;
                    self.patch(otherwise);
                    self.controlled_statement(alternate, depth)?;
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
                self.controlled_statement(body, depth)?;
                self.emit(Op::Jump(start))?;
                self.patch(end);
            }
            Statement::DoWhile {
                condition, body, ..
            } => {
                let start = self.emit(Op::Step(None))?;
                self.controlled_statement(body, depth)?;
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
                // The lexical for-head shadows the enclosing environment
                // through condition, body and update. Per-iteration environment
                // identity cannot escape a proved scalar-only program: values
                // are carried forward in the same slot, and block-local lets
                // are explicitly reinitialized on every entry.
                self.scopes.push(BTreeMap::new());
                if let Some(initializer) = initializer {
                    self.declare_lexicals(initializer)?;
                    self.statement(initializer, depth)?;
                }
                let start = self.emit(Op::Step(None))?;
                let end = if let Some(condition) = condition {
                    self.expression(condition, depth)?;
                    Some(self.emit(Op::JumpFalse(0))?)
                } else {
                    None
                };
                self.controlled_statement(body, depth)?;
                if let Some(update) = update {
                    self.expression(update, depth)?;
                    self.emit(Op::Pop)?;
                }
                self.emit(Op::Jump(start))?;
                if let Some(end) = end {
                    self.patch(end);
                }
                self.scopes.pop();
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
                let slot = self.slot(expression)?;
                self.emit(Op::Load(slot))?;
            }
            Expr::Member {
                object, property, ..
            } => {
                let slot = self.property_slot(object, property)?;
                // The ordinary Member path charges evaluation of its base
                // identifier and get_member, in addition to the Expr step.
                self.emit(Op::Step(None))?;
                self.emit(Op::Step(None))?;
                self.emit(Op::Load(slot))?;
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
                let slot = self.writable_slot(target)?;
                self.emit(Op::Update(slot, *operator, *prefix))?;
            }
            Expr::Assignment {
                target,
                value,
                parenthesized_target,
                ..
            } => {
                let slot = self.writable_slot(target)?;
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
                let slot = self.writable_slot(target)?;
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
    pub(super) guarded_fields_executed: usize,
    pub(super) guarded_fields_rejected: usize,
    pub(super) number_executed: usize,
    pub(super) fused_calls_executed: usize,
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
        // numeric_vm_enabled already excludes statement, depth, binding,
        // step and frame tracing at runtime initialization. A future
        // debugger/interrupt checkpoint must likewise disable compact
        // execution or use a precise tier before entry, not silently skip it.
        if !self.numeric_vm_enabled || !self.pending_loop_labels.is_empty() {
            return None;
        }
        let program = function
            .numeric_vm
            .get_or_init(|| Program::compile(function).map(Box::new));
        let Some(program) = program else {
            if self.numeric_vm_stats_enabled {
                self.numeric_vm_stats.fallback += 1;
            }
            return None;
        };
        if self.numeric_vm_stats_enabled {
            self.numeric_vm_stats.eligible += 1;
        }
        let property_plan = program.property_plan.as_deref();
        let frame = if let Some(plan) = property_plan {
            program.guarded_frame(plan, &self.realm, arguments)
        } else {
            program.frame(arguments)
        };
        let Some(frame) = frame else {
            if self.numeric_vm_stats_enabled {
                self.numeric_vm_stats.fallback += 1;
                self.numeric_vm_stats.guarded_fields_rejected +=
                    usize::from(property_plan.is_some());
            }
            return None;
        };
        if self.numeric_vm_stats_enabled {
            self.numeric_vm_stats.guarded_fields_executed += usize::from(property_plan.is_some());
        }
        // Preserve the ordinary symbolic frame and exact budget/offset; no GC,
        // callback, or JS allocation can run while the scalar frame is active.
        self.call_stack.push(CallFrame::Function(index));
        let typed = program.number.as_ref().and_then(|proof| {
            proof.run(
                &program.code,
                &frame,
                self.steps_remaining,
                self.last_statement_offset,
            )
        });
        if self.numeric_vm_stats_enabled {
            self.numeric_vm_stats.number_executed += usize::from(typed.is_some());
            self.numeric_vm_stats.fused_calls_executed +=
                usize::from(program.code.fused_operations > 0);
        }
        let output = match typed
            .unwrap_or_else(|| program.run(frame, self.steps_remaining, self.last_statement_offset))
        {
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
    fn fallback_function_metadata_keeps_only_lazy_pointer_cache() {
        use std::{cell::OnceCell, mem::size_of};
        // Measure the actual formerly-inline Program cell type against the
        // new lazily boxed cell on this compiler/target. The Program itself
        // is unchanged; only eligible calls can allocate its Box.
        let inline = size_of::<OnceCell<Option<Program>>>();
        let boxed = size_of::<OnceCell<Option<Box<Program>>>>();
        let function = size_of::<UserFunction>();
        eprintln!(
            "numeric VM metadata: inline cell {inline}, boxed cell {boxed}, UserFunction {function}"
        );
        assert!(
            boxed < inline,
            "fallback metadata must not embed the VM program"
        );
        assert!(boxed <= 2 * size_of::<usize>());
        let cell: OnceCell<Option<Box<Program>>> = OnceCell::new();
        assert!(cell.get().is_none());
        cell.set(None).unwrap();
        assert!(cell.get().is_some_and(Option::is_none));
    }

    #[test]
    fn typed_number_loop_proves_lexical_reentry_and_guards_nonnumeric_arguments() {
        let stats = parity(
            r"
            function calc(seed,n){
                let x=seed|0;
                for(let j=0;j<n;j++){
                    const next=((x*31+j)^17)|0;
                    x=next;
                }
                return x>>>0;
            }
            [calc(3,5),calc(true,5)].join('|');
            ",
            "69698062|12470544",
        );
        assert_eq!(stats.executed, 2);
        assert_eq!(stats.number_executed, 1);
    }

    #[test]
    fn typed_number_guarded_fields_and_nonfinite_signed_zero_match_scalar() {
        let stats = parity(
            r"
            function calc(p,n){let x=0;for(let i=0;i<n;i++){x=x+p.a*p.b+i;}return x;}
            function signs(n){let z=-0;for(let i=0;i<n;i++){z=z*1;}return 1/z;}
            function nan(n){let v=0/0;for(let i=0;i<n;i++){v=v+1;}return v!==v?1:0;}
            [calc({a:2,b:3},4),calc({a:true,b:3},4),signs(2),nan(3)].join('|');
            ",
            "30|18|-Infinity|1",
        );
        assert_eq!(stats.executed, 4);
        assert_eq!(stats.guarded_fields_executed, 2);
        assert_eq!(stats.number_executed, 3);
    }

    #[test]
    fn typed_number_bitwise_wrap_shift_fraction_nonfinite_and_remainder_are_exact() {
        let stats = parity(
            r"
            function bits(a,b,n){
                let x=a;
                for(let i=0;i<n;i++){
                    x=(x|0)^(b&-1);
                    x=(x<<33)^(x>>>35);
                    x=(x>>2)+(~i);
                }
                return x>>>0;
            }
            function rem(a,b,n){
                let x=a;
                for(let i=0;i<n;i++){x=(x%b)/1;}
                return 1/x;
            }
            [bits(4294967297.75,-4294967298.25,3),bits(NaN,Infinity,1),bits(-0,-0,2),
                rem(-0,3,2),rem(1,0,1)].join('|');
            ",
            "4198367229|4294967295|4160749566|-Infinity|NaN",
        );
        assert_eq!(stats.executed, 5);
        assert_eq!(stats.number_executed, 5);
    }

    #[test]
    fn typed_number_branch_resource_budget_exact_at_every_charge() {
        let source = "function branch(n){let sum=0;for(let i=0;i<n;i++){if(i&1){sum+=i*2;}else{sum+=i+1;}}return sum;} branch(3);";
        let complete = run(source, false, None);
        assert_eq!(complete.value.unwrap(), "6");
        for budget in 1..=complete.steps + 1 {
            let ast = run(source, false, Some(budget));
            let vm = run(source, true, Some(budget));
            assert_eq!(ast.value, vm.value, "value/error parity budget {budget}");
            assert_eq!(ast.steps, vm.steps, "step parity budget {budget}");
            assert_eq!(ast.offset, vm.offset, "offset parity budget {budget}");
            assert_eq!(
                ast.active_calls, vm.active_calls,
                "call depth budget {budget}"
            );
            assert_eq!(
                ast.stack_frames, vm.stack_frames,
                "call stack budget {budget}"
            );
        }
        assert_eq!(run(source, true, None).stats.number_executed, 1);
    }

    #[test]
    fn typed_number_rejects_ambiguous_joins_and_boolean_number_identity() {
        let stats = parity(
            r"
            function mixed(n){
                let total=0;for(let i=0;i<n;i++){
                    if((i<1)===1){total+=100;}else{total+=i;}
                }return total;
            }
            function ambiguous(n){
                let x=0;for(let i=0;i<n;i++){
                    if(i&1){x=true;}else{x=2;}
                }return x+1;
            }
            [mixed(3),ambiguous(3)].join('|');
            ",
            "3|3",
        );
        assert_eq!(stats.executed, 2);
        assert_eq!(stats.number_executed, 0);
    }

    #[test]
    fn pure_superinstructions_fuse_register_constant_and_store_pop_without_changing_charge() {
        let raw = [
            Op::Step(Some(1)),
            Op::Load(0),
            Op::Constant(Scalar::Number(2.0)),
            Op::Binary(BinaryOp::Multiply),
            Op::Constant(Scalar::Number(3.0)),
            Op::Binary(BinaryOp::Add),
            Op::Store(0),
            Op::Pop,
            Op::Load(0),
            Op::Load(1),
            Op::Binary(BinaryOp::BitwiseXor),
            Op::Return,
        ];
        let plain = CompactCode::compile(&raw, false).unwrap();
        assert_eq!(plain.instructions.len(), 11);
        assert_eq!(plain.fused_operations, 0);
        assert_eq!(plain.blocks[0].charges, 1);
        let plain_program = Program {
            code: plain,
            locals: 2,
            parameters: 0,
            property_plan: None,
            number: None,
        };
        let RunResult::Complete(plain_result) =
            plain_program.run(vec![Scalar::Number(4.0), Scalar::Number(1.0)], 1, 0)
        else {
            panic!("compact-only tier");
        };
        assert_eq!(plain_result.value, JsValue::Number(10.0));
        assert_eq!((plain_result.remaining, plain_result.offset), (0, 1));
        let code = CompactCode::compile(&raw, true).unwrap();
        assert_eq!(code.instructions.len(), 5);
        assert_eq!(code.fused_operations, 6);
        assert!(matches!(
            code.instructions[0],
            Instruction::LocalConst(0, 0, BinaryOp::Multiply)
        ));
        assert!(matches!(
            code.instructions[1],
            Instruction::BinaryConst(1, BinaryOp::Add)
        ));
        assert!(matches!(code.instructions[2], Instruction::StorePop(0)));
        assert!(matches!(
            code.instructions[3],
            Instruction::LocalLocal(0, 1, BinaryOp::BitwiseXor)
        ));
        assert_eq!(code.blocks[0].charges, 1);
        assert!(std::mem::size_of::<Instruction>() < std::mem::size_of::<Op>());
        let program = Program {
            code,
            locals: 2,
            parameters: 0,
            property_plan: None,
            number: None,
        };
        let RunResult::Complete(result) =
            program.run(vec![Scalar::Number(4.0), Scalar::Number(1.0)], 1, 0)
        else {
            panic!("fused operations must complete on the original budget");
        };
        assert_eq!(result.value, JsValue::Number(10.0));
        assert_eq!((result.remaining, result.offset), (0, 1));

        let stats = parity(
            r"
            function noncommutative(a,b){
                let x = 20-a;
                x = x-b;
                x = x / a;
                x = x - b;
                return x + (1 / -0 < 0 ? 2 : 0);
            }
            noncommutative(2,3);
            ",
            "6.5",
        );
        assert_eq!(stats.executed, 1);
    }

    #[test]
    fn compact_code_removes_step_dispatch_and_precharges_only_taken_blocks() {
        let raw = [
            Op::Step(Some(10)),
            Op::Constant(Scalar::Boolean(false)),
            Op::JumpFalse(6),
            Op::Step(Some(20)),
            Op::Constant(Scalar::Number(99.0)),
            Op::Return,
            Op::Step(None),
            Op::Step(Some(30)),
            Op::Constant(Scalar::Number(7.0)),
            Op::Return,
        ];
        let code = CompactCode::compile(&raw, true).unwrap();
        assert_eq!(code.instructions.len(), 6);
        assert_eq!(code.blocks.len(), 3);
        assert_eq!(code.constants.len(), 3);
        assert_eq!(code.markers.len(), 3);
        assert!(std::mem::size_of::<Instruction>() < std::mem::size_of::<Op>());
        assert!(matches!(code.instructions[1], Instruction::JumpFalse(2)));
        assert_eq!(code.charge(code.blocks[2], 0, 10), Err(10));
        assert_eq!(code.charge(code.blocks[2], 1, 10), Err(30));
        assert_eq!(code.charge(code.blocks[2], 2, 10), Ok((0, 30)));
        assert!(CompactCode::compile(&[Op::Jump(99)], true).is_none());
        let program = Program {
            code,
            locals: 0,
            parameters: 0,
            property_plan: None,
            number: None,
        };
        assert!(matches!(
            program.run(Vec::new(), 0, 0),
            RunResult::Exhausted(10)
        ));
        assert!(matches!(
            program.run(Vec::new(), 1, 0),
            RunResult::Exhausted(10)
        ));
        assert!(matches!(
            program.run(Vec::new(), 2, 0),
            RunResult::Exhausted(30)
        ));
        let RunResult::Complete(result) = program.run(Vec::new(), 3, 0) else {
            panic!("untaken branch must not be charged");
        };
        assert_eq!(result.value, JsValue::Number(7.0));
        assert_eq!((result.remaining, result.offset), (0, 30));
    }

    #[test]
    fn compact_branch_budget_and_short_circuit_errors_match_ast_at_every_charge() {
        let source = r"
          function branch(n) {
              let x=0;
              for(let i=0;i<n;i++) {
                  x += i & 1 ? 2 : 1;
                  if(i & 1){ x = x + (false && (x = 999) || 3); }
                  else { x += null ?? 4; }
              }
              return x;
          }
          branch(3);
        ";
        let complete = run(source, false, None);
        assert_eq!(complete.value.unwrap(), "15");
        for budget in 1..=complete.steps + 1 {
            let ast = run(source, false, Some(budget));
            let vm = run(source, true, Some(budget));
            assert_eq!(ast.value, vm.value, "value/error parity budget {budget}");
            assert_eq!(ast.steps, vm.steps, "step parity budget {budget}");
            assert_eq!(ast.offset, vm.offset, "offset parity budget {budget}");
            assert_eq!(
                ast.active_calls, vm.active_calls,
                "call depth budget {budget}"
            );
            assert_eq!(
                ast.stack_frames, vm.stack_frames,
                "call stack budget {budget}"
            );
        }
        assert_eq!(run(source, true, None).stats.executed, 1);
    }

    #[test]
    fn potentially_throwing_or_observable_member_calls_still_use_precise_ast() {
        let stats = parity(
            r"
            let trace = '';
            function read(o, choose){
                if (choose) { return o.value + 1; }
                return 0;
            }
            const o = { get value(){ trace += 'g'; throw new Error('first'); } };
            const first = read(o,false);
            try { read(o,true); } catch(e){ trace += e.message; }
            [first, trace].join('|');
            ",
            "0|gfirst",
        );
        assert_eq!(stats.executed, 0);
        assert_eq!(stats.guarded_fields_rejected, 2);
    }

    #[test]
    fn guarded_fields_are_snapshotted_per_call_with_lexical_and_scalar_slots() {
        let stats = parity(
            r"
            function score(cfg, n) {
                let total = 0;
                for (let i = 0; i < n; i++) {
                    const delta = cfg.scale + i;
                    total += delta * cfg.weight + cfg.enabled;
                    { const cfg = 2; total += cfg; }
                }
                return total + cfg.bias;
            }
            const data = {scale: 3, weight: 2, enabled: true, bias: 4};
            const first = score(data, 3);
            data.scale = 4;
            Object.defineProperty(data,'weight',{value: 3,writable:false});
            const next = score(data, 3);
            [first, next, score(Object.freeze({scale:1,weight:1,enabled:false,bias:0}),2)].join('|');
            ",
            "37|58|7",
        );
        assert_eq!(stats.executed, 3);
        assert_eq!(stats.guarded_fields_executed, 3);
    }

    #[test]
    fn property_guard_falls_back_without_running_getters_proxies_or_coercion_early() {
        let stats = parity(
            r"
            function score(cfg, twice) {
                return twice ? cfg.value + cfg.value : cfg.value;
            }
            let calls = 0, trace = '';
            const getter = {get value(){calls++; trace += 'g'; return calls;}};
            const proxy = new Proxy({value: 5}, {get(t,k,r){trace += 'p'; return Reflect.get(t,k,r);}});
            const inherited = Object.create({value: 7});
            const object = {value: {valueOf(){trace += 'v'; return 9;}}};
            const plain = {value: 2};
            const a = score(plain,true);
            Object.defineProperty(plain,'value',{get(){trace += 'd';return 4;}});
            [a, score(getter,true), score(proxy,true), score(inherited,true),
                score(object,true), score(plain,true), calls, trace].join('|');
            ",
            "4|3|10|14|18|8|2|ggppvvdd",
        );
        assert_eq!(stats.executed, 1);
        assert_eq!(stats.guarded_fields_executed, 1);
        assert_eq!(stats.guarded_fields_rejected, 5);
        assert!(stats.fallback >= 5);
    }

    #[test]
    fn property_specialization_refuses_alias_mutation_shadow_and_exotic_bases() {
        let stats = parity(
            r"
            function mutate(p){p.value++;return p.value;}
            function rebind(p){p={value:4};return p.value;}
            function vardef(p){var p={value:5};return p.value;}
            function alias(p){const q=p;return q.value;}
            function identity(p){return p === p ? p.value : 0;}
            function local(p){ { const p={value:6}; return p.value; } }
            function scalar(p){return p.length;}
            function branch(p, choose){if(choose){return p.value;}return 7;}
            const data={value:1};
            [mutate(data),rebind(data),vardef(data),alias(data),identity(data),local(data),
              scalar([3,4]),scalar('abc'),branch(null,false),data.value].join('|');
            ",
            "2|4|5|2|2|6|2|3|7|2",
        );
        assert_eq!(stats.executed, 0);
        assert_eq!(stats.guarded_fields_executed, 0);
        assert_eq!(stats.guarded_fields_rejected, 3);
        assert!(stats.fallback >= 9);
    }

    #[test]
    fn own_scalar_null_undefined_boolean_and_nan_match_ast() {
        let stats = parity(
            r"
            function read(a,b){
                return (a.x === void 0 ? 1 : 0) + (a.y == null ? 2 : 0)
                    + (b.x ? 4 : 0) + (b.n !== b.n ? 8 : 0)
                    + (1 / b.zero < 0 ? 16 : 0);
            }
            read({x:undefined,y:null},{x:true,n:NaN,zero:-0});
            ",
            "31",
        );
        assert_eq!(stats.executed, 1);
    }

    #[test]
    fn guarded_formal_bitsets_cross_word_boundaries_and_reject_late_scalar_use() {
        let parameters = (0..70)
            .map(|index| format!("p{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let arguments = (0..70)
            .map(|index| match index {
                65 => "{value:7}",
                69 => "{value:9}",
                _ => "0",
            })
            .collect::<Vec<_>>()
            .join(",");
        let source = format!(
            "function read({parameters}){{return p69.value + p0 + p65.value;}} read({arguments});"
        );
        let stats = parity(&source, "16");
        assert_eq!(stats.guarded_fields_executed, 1);
        let stats = parity(
            "function read(p){let x=p.value;return x+(p===p?1:0);} read({value:5});",
            "6",
        );
        assert_eq!(stats.executed, 0);
        assert_eq!(stats.guarded_fields_executed, 0);
    }

    #[test]
    fn resource_limit_at_every_guarded_member_expression_step_matches_ast() {
        let source = "function read(cfg,n){let sum=0;for(let i=0;i<n;i++){sum+=cfg.a*cfg.b+i;}return sum;} read({a:3,b:2},4);";
        let complete = run(source, false, None);
        assert_eq!(complete.value.unwrap(), "30");
        for budget in 1..=complete.steps + 1 {
            let ast = run(source, false, Some(budget));
            let vm = run(source, true, Some(budget));
            assert_eq!(ast.value, vm.value, "value/error parity budget {budget}");
            assert_eq!(ast.steps, vm.steps, "step parity budget {budget}");
            assert_eq!(ast.offset, vm.offset, "offset parity budget {budget}");
            assert_eq!(
                ast.active_calls, vm.active_calls,
                "call depth budget {budget}"
            );
            assert_eq!(
                ast.stack_frames, vm.stack_frames,
                "call stack budget {budget}"
            );
        }
        let stats = run(source, true, None).stats;
        assert_eq!(stats.executed, 1);
        assert_eq!(stats.number_executed, 1);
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
        assert_eq!(vm.stats.number_executed, 0);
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
    fn lexical_scalar_and_guarded_property_are_eligible_but_closures_arguments_and_effects_stay_on_ast()
     {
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
        assert_eq!(stats.executed, 2);
        assert_eq!(stats.guarded_fields_executed, 1);
        assert!(stats.fallback >= 5);
    }

    #[test]
    fn lexical_for_shadowing_and_block_reentry_keep_values_and_steps() {
        let stats = parity(
            r"
            function modern(n) {
                let i = 40, total = 0;
                for (let i = 0, j = n; i < n; i++, j--) {
                    let fresh;
                    const base = i + j;
                    if (fresh == null) total += 1;
                    fresh = base;
                    { let i = base; const doubled = i * 2; total += doubled; }
                    total += fresh;
                }
                return total + i;
            }
            modern(4);
            ",
            "92",
        );
        assert_eq!(stats.executed, 1);
        assert!(stats.steps > 100);
    }

    #[test]
    fn var_hoisting_and_lexical_shadowing_use_distinct_slots() {
        let stats = parity(
            r"
            function scopes(n) {
                var a=1;
                let b=2;
                { let a=3; a++; b += a; }
                for (let b=0; b<n; b++) {
                    var z=b;
                    const c=b+1;
                    a+=c;
                }
                return a*100+b*10+z;
            }
            scopes(3);
            ",
            "762",
        );
        assert_eq!(stats.executed, 1);
    }

    #[test]
    fn while_do_and_const_for_head_reenter_lexical_scopes() {
        let stats = parity(
            r"
            function repeat(n) {
                let i=0, total=0;
                while(i<n) {
                    let local;
                    if(local==null) total++;
                    local=i++;
                }
                do {
                    let local;
                    if(local==null) total++;
                    local=i++;
                } while(i<n+2);
                for(const amount=3; i<n+4; i++) {
                    let local;
                    if(local==null) total+=amount;
                    local=i;
                }
                return total;
            }
            repeat(3);
            ",
            "11",
        );
        assert_eq!(stats.executed, 1);
    }

    #[test]
    fn const_shadow_and_sequential_lexical_initializers_are_safe() {
        let stats = parity(
            r"
            function values() {
                const x=2, y=x+1;
                let total=y;
                { let x=3; total+=++x; }
                let z=total, w=z+1;
                return x*100+total*10+w;
            }
            values();
            ",
            "278",
        );
        assert_eq!(stats.executed, 1);
    }

    #[test]
    fn temporal_dead_zone_and_const_writes_keep_original_ast_errors() {
        for source in [
            "var x=7; function f(){var a=0; {a=x; let x=1;} return a;} f();",
            "function f(){let a=b,b=1; return a;} f();",
            "function f(){let x=x; return x;} f();",
            "function f(){x=2; let x=1;return x;} f();",
            "function f(){const x=1; x=2;return x;} f();",
            "function f(){const x=1; return x++;} f();",
            "function f(){const x=1; x+=2;return x;} f();",
            "function f(){let i=7; for(let i=i;i<9;i++){} return i;} f();",
        ] {
            let ast = run(source, false, None);
            let vm = run(source, true, None);
            let ast_error = ast.value.unwrap_err();
            let vm_error = vm.value.unwrap_err();
            assert_eq!(ast_error.to_string(), vm_error.to_string(), "{source}");
            assert_eq!(ast_error.offset(), vm_error.offset(), "{source}");
            assert_eq!(ast.steps, vm.steps, "{source}");
            assert_eq!(ast.offset, vm.offset, "{source}");
            assert_eq!(vm.stats.executed, 0, "{source}");
            assert!(vm.stats.fallback >= 1, "{source}");
        }
    }

    #[test]
    fn potential_tdz_const_paths_and_escaping_loop_closures_stay_on_ast() {
        let stats = parity(
            r"
            var x=9;
            function tdz(flag) {
                if(flag){let x=x;return x;}
                const answer=2;
                return answer;
            }
            function immutable(flag) {
                const answer=3; if(flag)answer=4; return answer;
            }
            function outside() {{let x=2;} return x;}
            function capture() {
                var a,b;
                for(let i=0;i<2;i++){
                    if(i===0)a=()=>i; else b=()=>i;
                }
                return a()*10+b();
            }
            [tdz(false),immutable(false),outside(),capture()].join('|');
            ",
            "2|3|9|1",
        );
        assert_eq!(stats.executed, 0);
        assert!(stats.fallback >= 6);
    }

    #[test]
    fn lexical_loop_resource_error_matches_ast_position_and_budget() {
        let source = "function f(n){let i=0;while(i<n){const x=i;i=x+1;}return i;} f(200);";
        let ast = run(source, false, Some(57));
        let vm = run(source, true, Some(57));
        let ast_error = ast.value.unwrap_err();
        let vm_error = vm.value.unwrap_err();
        assert_eq!(ast_error.to_string(), vm_error.to_string());
        assert_eq!(ast_error.offset(), vm_error.offset());
        assert_eq!(ast.steps, vm.steps);
        assert_eq!(ast.offset, vm.offset);
        assert_eq!(vm.stats.executed, 1);
        assert_eq!(vm.stats.fallback, 0);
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
