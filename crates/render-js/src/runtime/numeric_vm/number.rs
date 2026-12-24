//! A conservative loop-only Number tier on the compact pure VM.
//!
//! A bounded abstract interpretation proves the type of every reachable
//! operand, local read, branch and return before native `f64` execution. A
//! disagreement at a join is unknown, never a speculative assumption. Guard
//! all numeric input slots at call entry or use the existing scalar VM before
//! executing anything. The frame holds no object references or effects, and
//! the exact compact block charge/offset metadata is shared by both tiers.
//! No reassociation or implicit Number/Boolean coercion is permitted.

use super::{CompactCode, Execution, Instruction, MAX_CODE, PropertyPlan, RunResult, Scalar};
use crate::JsValue;
use crate::parser::{BinaryOp, UnaryOp};
use crate::runtime::convert::uint32_of_number;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Number,
    Boolean,
    Undefined,
    Null,
    Unknown,
}

impl Kind {
    fn scalar(value: Scalar) -> Self {
        match value {
            Scalar::Number(_) => Self::Number,
            Scalar::Boolean(_) => Self::Boolean,
            Scalar::Undefined => Self::Undefined,
            Scalar::Null => Self::Null,
        }
    }

    fn known(self) -> Option<Self> {
        (self != Self::Unknown).then_some(self)
    }

    fn condition(self) -> Option<()> {
        matches!(self, Self::Number | Self::Boolean).then_some(())
    }
}

#[derive(Clone)]
struct State {
    locals: Vec<Kind>,
    stack: Vec<Kind>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Next,
    Jump(usize),
    Branch(usize),
    Return,
}

fn binary_kind(operator: BinaryOp, left: Kind, right: Kind) -> Option<Kind> {
    if left != Kind::Number || right != Kind::Number {
        return None;
    }
    Some(match operator {
        BinaryOp::Add
        | BinaryOp::Subtract
        | BinaryOp::Multiply
        | BinaryOp::Divide
        | BinaryOp::Remainder
        | BinaryOp::BitwiseAnd
        | BinaryOp::BitwiseOr
        | BinaryOp::BitwiseXor
        | BinaryOp::LeftShift
        | BinaryOp::RightShift
        | BinaryOp::UnsignedRightShift => Kind::Number,
        BinaryOp::Less
        | BinaryOp::LessEqual
        | BinaryOp::Greater
        | BinaryOp::GreaterEqual
        | BinaryOp::StrictEqual
        | BinaryOp::StrictNotEqual
        | BinaryOp::Equal
        | BinaryOp::NotEqual => Kind::Boolean,
        _ => return None,
    })
}

fn unary_kind(operator: UnaryOp, value: Kind) -> Option<Kind> {
    match operator {
        UnaryOp::Not => value.condition().map(|()| Kind::Boolean),
        UnaryOp::Plus | UnaryOp::Minus | UnaryOp::BitwiseNot if value == Kind::Number => {
            Some(Kind::Number)
        }
        UnaryOp::Void => value.known().map(|_| Kind::Undefined),
        _ => None,
    }
}

impl State {
    fn local(&self, slot: u16) -> Option<Kind> {
        self.locals.get(usize::from(slot)).copied()?.known()
    }

    fn set_local(&mut self, slot: u16, value: Kind) -> Option<()> {
        *self.locals.get_mut(usize::from(slot))? = value.known()?;
        Some(())
    }

    fn pop(&mut self) -> Option<Kind> {
        self.stack.pop()?.known()
    }

    fn binary(&mut self, operator: BinaryOp, left: Kind, right: Kind) -> Option<()> {
        self.stack.push(binary_kind(operator, left, right)?);
        Some(())
    }

    /// Joins only degrade information. An unknown local can become known
    /// again after a definite store, which allows ordinary loop lexical
    /// slots to be initialized on every iteration.
    fn join(&mut self, other: &Self) -> Option<bool> {
        if self.locals.len() != other.locals.len() || self.stack.len() != other.stack.len() {
            return None;
        }
        let mut changed = false;
        for (left, right) in self
            .locals
            .iter_mut()
            .zip(&other.locals)
            .chain(self.stack.iter_mut().zip(&other.stack))
        {
            if *left != *right && *left != Kind::Unknown {
                *left = Kind::Unknown;
                changed = true;
            }
        }
        Some(changed)
    }

    #[allow(clippy::too_many_lines, reason = "exhaustive instruction type proof")]
    fn transfer(&mut self, op: Instruction, constants: &[Scalar]) -> Option<Control> {
        let constant = |slot: u16| constants.get(usize::from(slot)).copied().map(Kind::scalar);
        match op {
            Instruction::Constant(slot) => self.stack.push(constant(slot)?),
            Instruction::Load(slot) => {
                let value = self.local(slot)?;
                self.stack.push(value);
            }
            Instruction::Store(slot) => {
                let value = self.stack.last().copied()?;
                self.set_local(slot, value)?;
            }
            Instruction::StorePop(slot) => {
                let value = self.pop()?;
                self.set_local(slot, value)?;
            }
            Instruction::Pop => {
                self.pop()?;
            }
            Instruction::Dup => self.stack.push(self.stack.last().copied()?.known()?),
            Instruction::Unary(operator) => {
                let value = self.pop()?;
                self.stack.push(unary_kind(operator, value)?);
            }
            Instruction::Binary(operator) => {
                let right = self.pop()?;
                let left = self.pop()?;
                self.binary(operator, left, right)?;
            }
            Instruction::BinaryConst(right, operator) => {
                let left = self.pop()?;
                self.binary(operator, left, constant(right)?)?;
            }
            Instruction::BinaryLocal(right, operator) => {
                let left = self.pop()?;
                let right = self.local(right)?;
                self.binary(operator, left, right)?;
            }
            Instruction::LocalConst(left, right, operator) => {
                let left = self.local(left)?;
                self.binary(operator, left, constant(right)?)?;
            }
            Instruction::ConstLocal(left, right, operator) => {
                let right = self.local(right)?;
                self.binary(operator, constant(left)?, right)?;
            }
            Instruction::LocalLocal(left, right, operator) => {
                let left = self.local(left)?;
                let right = self.local(right)?;
                self.binary(operator, left, right)?;
            }
            Instruction::Update(slot, operator, _) => {
                if self.local(slot)? != Kind::Number
                    || !matches!(operator, BinaryOp::Add | BinaryOp::Subtract)
                {
                    return None;
                }
                self.stack.push(Kind::Number);
            }
            Instruction::Jump(target) => return Some(Control::Jump(usize::from(target))),
            Instruction::JumpFalse(target) | Instruction::JumpTrue(target) => {
                self.pop()?.condition()?;
                return Some(Control::Branch(usize::from(target)));
            }
            // Nullish control needs type-sensitive execution. Leave it to
            // the existing scalar tier in this first Number prototype.
            Instruction::JumpNotNullish(_) => return None,
            Instruction::Return => {
                if self.pop()? != Kind::Number || !self.stack.is_empty() {
                    return None;
                }
                return Some(Control::Return);
            }
        }
        Some(Control::Next)
    }
}

fn propagate(
    states: &mut [Option<State>],
    queue: &mut VecDeque<usize>,
    target: usize,
    state: &State,
) -> Option<()> {
    let slot = states.get_mut(target)?;
    if let Some(existing) = slot {
        if existing.join(state)? {
            queue.push_back(target);
        }
    } else {
        *slot = Some(state.clone());
        queue.push_back(target);
    }
    Some(())
}

/// Verified entry guard. The executable instruction stream and block metadata
/// are shared with the scalar VM, not duplicated for this tier.
#[derive(Clone, Debug)]
pub(super) struct NumberProof {
    numeric_slots: Box<[u16]>,
    constants: Box<[f64]>,
}

impl NumberProof {
    pub(super) fn compile(
        code: &CompactCode,
        locals: usize,
        parameters: usize,
        property_plan: Option<&PropertyPlan>,
    ) -> Option<Self> {
        // Prefer the existing scalar fused path for small helper calls.
        // Bound cold proof cost and select only a genuine backedge.
        if code.blocks.len() < 2 || locals.checked_mul(code.blocks.len())? > 8192 {
            return None;
        }
        let backedge = code.blocks.iter().enumerate().any(|(index, block)| {
            code.instructions[usize::from(block.begin)..usize::from(block.end)]
                .iter()
                .any(|instruction| match *instruction {
                    Instruction::Jump(target)
                    | Instruction::JumpTrue(target)
                    | Instruction::JumpFalse(target) => usize::from(target) <= index,
                    _ => false,
                })
        });
        if !backedge {
            return None;
        }

        let mut entry = State {
            locals: vec![Kind::Undefined; locals],
            stack: Vec::new(),
        };
        let mut numeric_slots = Vec::new();
        for index in 0..parameters {
            // Guarded ordinary object formals themselves remain unobservable
            // undefined slots. Their own scalar snapshot slots are guarded
            // as Number instead.
            let object = property_plan.is_some_and(|plan| {
                plan.fields
                    .iter()
                    .any(|f| usize::from(f.parameter) == index)
            });
            if !object {
                *entry.locals.get_mut(index)? = Kind::Number;
                numeric_slots.push(u16::try_from(index).ok()?);
            }
        }
        if let Some(plan) = property_plan {
            for field in &plan.fields {
                *entry.locals.get_mut(usize::from(field.slot))? = Kind::Number;
                numeric_slots.push(field.slot);
            }
        }

        let mut states = vec![None; code.blocks.len()];
        *states.first_mut()? = Some(entry);
        let mut queue = VecDeque::from([0usize]);
        let mut visits = 0;
        let mut saw_return = false;
        while let Some(index) = queue.pop_front() {
            visits += 1;
            if visits > MAX_CODE {
                return None;
            }
            let mut state = states.get(index)?.as_ref()?.clone();
            let block = code.blocks.get(index)?;
            let instructions = code
                .instructions
                .get(usize::from(block.begin)..usize::from(block.end))?;
            let mut control = Control::Next;
            for (position, instruction) in instructions.iter().copied().enumerate() {
                control = state.transfer(instruction, &code.constants)?;
                if control != Control::Next && position + 1 != instructions.len() {
                    return None;
                }
            }
            match control {
                Control::Next => propagate(&mut states, &mut queue, index + 1, &state)?,
                Control::Jump(target) => propagate(&mut states, &mut queue, target, &state)?,
                Control::Branch(target) => {
                    propagate(&mut states, &mut queue, target, &state)?;
                    propagate(&mut states, &mut queue, index + 1, &state)?;
                }
                Control::Return => saw_return = true,
            }
        }
        saw_return.then(|| Self {
            numeric_slots: numeric_slots.into_boxed_slice(),
            constants: code
                .constants
                .iter()
                .copied()
                .map(number_representation)
                .collect(),
        })
    }

    /// The Number guard occurs before any block charges or execution. The
    /// scalar frame remains untouched, ready for exact fallback on a miss.
    /// One additional f64 frame is deliberately limited to loop programs,
    /// where allocation/conversion is amortized by repeated operations.
    #[inline(never)]
    #[allow(
        clippy::too_many_lines,
        reason = "explicit proved instruction dispatch"
    )]
    pub(super) fn run(
        &self,
        code: &CompactCode,
        frame: &[Scalar],
        mut remaining: usize,
        mut offset: usize,
    ) -> Option<RunResult> {
        if self
            .numeric_slots
            .iter()
            .any(|slot| !matches!(frame.get(usize::from(*slot)), Some(Scalar::Number(_))))
        {
            return None;
        }
        let mut values = Vec::with_capacity(frame.len() + 16);
        values.extend(frame.iter().copied().map(number_representation));
        let mut block_index = 0;
        loop {
            let block = code.blocks[block_index];
            match code.charge(block, remaining, offset) {
                Ok((next, last_offset)) => {
                    remaining = next;
                    offset = last_offset;
                }
                Err(failing_offset) => return Some(RunResult::Exhausted(failing_offset)),
            }
            let mut next_block = block_index + 1;
            for instruction in &code.instructions[usize::from(block.begin)..usize::from(block.end)]
            {
                match *instruction {
                    Instruction::Constant(slot) => values.push(self.constants[usize::from(slot)]),
                    Instruction::Load(slot) => values.push(values[usize::from(slot)]),
                    Instruction::Store(slot) => {
                        values[usize::from(slot)] = *values.last().expect("proved operand");
                    }
                    Instruction::StorePop(slot) => {
                        let value = values.pop().expect("proved operand");
                        values[usize::from(slot)] = value;
                    }
                    Instruction::Pop => {
                        values.pop();
                    }
                    Instruction::Dup => values.push(*values.last().expect("proved operand")),
                    Instruction::Unary(operator) => {
                        let top = values.last_mut().expect("proved operand");
                        *top = number_unary(operator, *top);
                    }
                    Instruction::Binary(operator) => {
                        let right = values.pop().expect("proved operand");
                        let left = values.last_mut().expect("proved operand");
                        *left = number_binary(operator, *left, right);
                    }
                    Instruction::BinaryConst(right, operator) => {
                        let right = self.constants[usize::from(right)];
                        let left = values.last_mut().expect("proved operand");
                        *left = number_binary(operator, *left, right);
                    }
                    Instruction::BinaryLocal(right, operator) => {
                        let right = values[usize::from(right)];
                        let left = values.last_mut().expect("proved operand");
                        *left = number_binary(operator, *left, right);
                    }
                    Instruction::LocalConst(left, right, operator) => {
                        let left = values[usize::from(left)];
                        let right = self.constants[usize::from(right)];
                        values.push(number_binary(operator, left, right));
                    }
                    Instruction::ConstLocal(left, right, operator) => {
                        let left = self.constants[usize::from(left)];
                        let right = values[usize::from(right)];
                        values.push(number_binary(operator, left, right));
                    }
                    Instruction::LocalLocal(left, right, operator) => {
                        let left = values[usize::from(left)];
                        let right = values[usize::from(right)];
                        values.push(number_binary(operator, left, right));
                    }
                    Instruction::Update(slot, operator, prefix) => {
                        let local = &mut values[usize::from(slot)];
                        let previous = *local;
                        let next = number_binary(operator, previous, 1.0);
                        *local = next;
                        values.push(if prefix { next } else { previous });
                    }
                    Instruction::Jump(target) => next_block = usize::from(target),
                    Instruction::JumpFalse(target) => {
                        if !truthy(values.pop().expect("proved operand")) {
                            next_block = usize::from(target);
                        }
                    }
                    Instruction::JumpTrue(target) => {
                        if truthy(values.pop().expect("proved operand")) {
                            next_block = usize::from(target);
                        }
                    }
                    Instruction::JumpNotNullish(_) => {
                        unreachable!("Number proof excludes nullish control")
                    }
                    Instruction::Return => {
                        return Some(RunResult::Complete(Execution {
                            value: JsValue::Number(values.pop().expect("proved numeric return")),
                            remaining,
                            offset,
                        }));
                    }
                }
            }
            block_index = next_block;
        }
    }
}

// Only representation conversion, not JavaScript coercion. The proof knows
// each constant/local kind and rejects any operation that would observe an
// unsupported coercion or confuse Boolean and Number.
fn number_representation(value: Scalar) -> f64 {
    match value {
        Scalar::Number(value) => value,
        Scalar::Boolean(value) => f64::from(u8::from(value)),
        Scalar::Undefined | Scalar::Null => 0.0,
    }
}

#[allow(
    clippy::float_cmp,
    reason = "ECMAScript Number truthiness checks exact zero"
)]
fn truthy(value: f64) -> bool {
    value != 0.0 && !value.is_nan()
}
fn boolean(value: bool) -> f64 {
    f64::from(u8::from(value))
}

#[allow(
    clippy::cast_possible_wrap,
    reason = "ECMAScript signed ToInt32 reinterprets all 32 bits"
)]
fn number_unary(operator: UnaryOp, value: f64) -> f64 {
    match operator {
        UnaryOp::Not => boolean(!truthy(value)),
        UnaryOp::Plus => value,
        UnaryOp::Minus => -value,
        UnaryOp::BitwiseNot => f64::from(!(uint32_of_number(value) as i32)),
        UnaryOp::Void => 0.0,
        _ => unreachable!("Number proof only admits supported unary operations"),
    }
}

#[allow(
    clippy::cast_possible_wrap,
    clippy::float_cmp,
    reason = "exact ECMAScript Number and ToInt32 semantics"
)]
fn number_binary(operator: BinaryOp, a: f64, b: f64) -> f64 {
    // No reassociation, contraction or approximate conversion. Every input
    // is proved Number, including non-finite values and signed zero.
    let int32 = |x| uint32_of_number(x) as i32;
    match operator {
        BinaryOp::Add => a + b,
        BinaryOp::Subtract => a - b,
        BinaryOp::Multiply => a * b,
        BinaryOp::Divide => a / b,
        BinaryOp::Remainder => a % b,
        BinaryOp::Less => boolean(a < b),
        BinaryOp::LessEqual => boolean(a <= b),
        BinaryOp::Greater => boolean(a > b),
        BinaryOp::GreaterEqual => boolean(a >= b),
        BinaryOp::StrictEqual | BinaryOp::Equal => boolean(a == b),
        BinaryOp::StrictNotEqual | BinaryOp::NotEqual => boolean(a != b),
        BinaryOp::BitwiseAnd => f64::from(int32(a) & int32(b)),
        BinaryOp::BitwiseOr => f64::from(int32(a) | int32(b)),
        BinaryOp::BitwiseXor => f64::from(int32(a) ^ int32(b)),
        BinaryOp::LeftShift => f64::from(int32(a).wrapping_shl(uint32_of_number(b))),
        BinaryOp::RightShift => f64::from(int32(a).wrapping_shr(uint32_of_number(b))),
        BinaryOp::UnsignedRightShift => {
            f64::from(uint32_of_number(a).wrapping_shr(uint32_of_number(b)))
        }
        _ => unreachable!("Number proof only admits supported binary operations"),
    }
}
