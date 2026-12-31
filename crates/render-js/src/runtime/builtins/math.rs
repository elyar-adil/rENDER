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

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::object::PropertyName;
use crate::runtime::convert::uint32_of_number;
use crate::runtime::eval::number_exponentiate;
use crate::value::JsSymbol;
use crate::value::{MathOp, NativeFunction, NumberOp};
use render_dom::Dom;

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_math_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::MathRandom => {
                let mut state = self.random_state;
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                self.random_state = state;
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "53-bit mantissa division yields a uniform f64 in [0, 1)"
                )]
                let value = (state >> 11) as f64 / (1u64 << 53) as f64;
                Ok(JsValue::Number(value))
            }
            NativeFunction::MathAbs => self.math_unary(dom, arguments, f64::abs),
            NativeFunction::MathCeil => self.math_unary(dom, arguments, f64::ceil),
            NativeFunction::MathFloor => self.math_unary(dom, arguments, f64::floor),
            NativeFunction::MathMax => self.math_min_max(dom, arguments, true),
            NativeFunction::MathMin => self.math_min_max(dom, arguments, false),
            NativeFunction::MathPow => self.math_pow(dom, arguments),
            NativeFunction::MathSumPrecise => self.math_sum_precise(dom, arguments),
            NativeFunction::MathRound => self.math_unary(dom, arguments, js_math_round),
            NativeFunction::MathSqrt => self.math_unary(dom, arguments, f64::sqrt),
            NativeFunction::MathOp(operation) => self.math_operation(dom, operation, arguments),
            NativeFunction::NumberOp(operation) => Ok(JsValue::Boolean(match operation {
                // §21.1.2: these never coerce; a non-number is simply false.
                _ if !matches!(arguments.first(), Some(JsValue::Number(_))) => false,
                NumberOp::IsNaN => {
                    matches!(arguments.first(), Some(JsValue::Number(n)) if n.is_nan())
                }
                NumberOp::IsFinite => {
                    matches!(arguments.first(), Some(JsValue::Number(n)) if n.is_finite())
                }
                NumberOp::IsInteger => {
                    matches!(arguments.first(), Some(JsValue::Number(n)) if n.is_finite() && n.trunc() == *n)
                }
                NumberOp::IsSafeInteger => matches!(
                    arguments.first(),
                    Some(JsValue::Number(n))
                        if n.is_finite() && n.trunc() == *n && n.abs() <= 9_007_199_254_740_991.0
                ),
            })),
            other => self.dispatch_json_native(dom, other, receiver, arguments),
        }
    }
}

pub(in crate::runtime) fn js_math_round(value: f64) -> f64 {
    if value.is_nan() || value.is_infinite() || value == 0.0 {
        return value;
    }
    // §21.3.2.28: round half toward +infinity. `floor(x + 0.5)` is wrong for
    // 0.49999999999999994 (the sum rounds up to 1) and loses the sign of -0.
    let floor = value.floor();
    let rounded = if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    if rounded == 0.0 && value < 0.0 {
        -0.0
    } else {
        rounded
    }
}

impl JsRuntime {
    /// The pure-`f64` `Math` functions (ECMA-262 §21.3.2).
    fn math_operation(
        &mut self,
        dom: &mut Dom,
        operation: MathOp,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let mut argument = |index: usize| -> Result<f64, JsError> {
            let value = arguments.get(index).cloned().unwrap_or(JsValue::Undefined);
            self.to_number_value(dom, &value)
        };
        let value = match operation {
            MathOp::Sin => argument(0)?.sin(),
            MathOp::Cos => argument(0)?.cos(),
            MathOp::Tan => argument(0)?.tan(),
            MathOp::Asin => argument(0)?.asin(),
            MathOp::Acos => argument(0)?.acos(),
            MathOp::Atan => argument(0)?.atan(),
            MathOp::Sinh => argument(0)?.sinh(),
            MathOp::Cosh => argument(0)?.cosh(),
            MathOp::Tanh => argument(0)?.tanh(),
            MathOp::Asinh => argument(0)?.asinh(),
            MathOp::Acosh => argument(0)?.acosh(),
            MathOp::Atanh => argument(0)?.atanh(),
            MathOp::Log => argument(0)?.ln(),
            MathOp::Log2 => argument(0)?.log2(),
            MathOp::Log10 => argument(0)?.log10(),
            MathOp::Log1p => argument(0)?.ln_1p(),
            MathOp::Exp => argument(0)?.exp(),
            MathOp::Expm1 => argument(0)?.exp_m1(),
            MathOp::Sign => {
                let value = argument(0)?;
                if value.is_nan() || value == 0.0 {
                    value
                } else {
                    value.signum()
                }
            }
            MathOp::Trunc => argument(0)?.trunc(),
            MathOp::Cbrt => argument(0)?.cbrt(),
            MathOp::Fround => f64::from(argument(0)? as f32),
            MathOp::F16round => crate::float16::f16_value(crate::float16::f16_bits(argument(0)?)),
            MathOp::Clz32 => f64::from(uint32_of_number(argument(0)?).leading_zeros()),
            MathOp::Imul => f64::from(
                (uint32_of_number(argument(0)?).wrapping_mul(uint32_of_number(argument(1)?)))
                    as i32,
            ),
            MathOp::Atan2 => argument(0)?.atan2(argument(1)?),
            MathOp::Hypot => {
                let mut sum = 0.0_f64;
                let mut infinite = false;
                let mut nan = false;
                for index in 0..arguments.len() {
                    let value = argument(index)?;
                    infinite |= value.is_infinite();
                    nan |= value.is_nan();
                    sum += value * value;
                }
                if infinite {
                    f64::INFINITY
                } else if nan {
                    f64::NAN
                } else {
                    sum.sqrt()
                }
            }
        };
        Ok(JsValue::Number(value))
    }

    pub(in crate::runtime) fn math_unary(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
        operation: impl FnOnce(f64) -> f64,
    ) -> Result<JsValue, JsError> {
        let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        Ok(JsValue::Number(operation(
            self.to_number_value(dom, &value)?,
        )))
    }

    pub(in crate::runtime) fn math_min_max(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
        maximum: bool,
    ) -> Result<JsValue, JsError> {
        let mut result = if maximum {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
        for argument in arguments {
            // All arguments are coerced in order, even after a NaN.
            let value = self.to_number_value(dom, argument)?;
            if value.is_nan() {
                result = f64::NAN;
            } else if (maximum && value > result)
                || (!maximum && value < result)
                || (value == 0.0 && result == 0.0 && value.is_sign_positive() == maximum)
            {
                // Among numerical ties choose +0 for max, -0 for min.
                result = value;
            }
        }
        Ok(JsValue::Number(result))
    }

    pub(in crate::runtime) fn math_pow(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let base = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let exponent = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        let base = self.to_number_value(dom, &base)?;
        let exponent = self.to_number_value(dom, &exponent)?;
        Ok(JsValue::Number(number_exponentiate(base, exponent)))
    }
    /// ECMA-262 Math.sumPrecise consumes the iterator even after a nonfinite
    /// value. Unlike other Math methods it requires actual Numbers, not
    /// coercible values.
    fn math_sum_precise(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let items = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let target = self.to_object(&items)?;
        let method = self.with_transient_roots(&[target], |runtime| {
            runtime.get_property_from(
                dom,
                target,
                &PropertyName::Symbol(JsSymbol::well_known("@@iterator")),
                items.clone(),
            )
        })?;
        let JsValue::Object(method) = method else {
            return Err(JsError::type_error("Math.sumPrecise requires an iterable"));
        };
        if !Self::is_callable_object(method, &self.realm) {
            return Err(JsError::type_error("iterator method is not callable"));
        }
        let result = self.call_with_this(dom, method, &[], items)?;
        let JsValue::Object(iterator) = result else {
            return Err(JsError::type_error("iterator result is not an object"));
        };
        self.with_transient_roots(&[iterator], |runtime| {
            let next = runtime.get_member(dom, iterator, "next")?;
            let JsValue::Object(next) = next else {
                return Err(JsError::type_error("iterator next is not callable"));
            };
            if !Self::is_callable_object(next, &runtime.realm) {
                return Err(JsError::type_error("iterator next is not callable"));
            }
            runtime.with_transient_roots(&[next], |runtime| {
                let mut count = 0_u64;
                let mut sum = PreciseSum::new();
                // Abrupt completion of IteratorStepValue itself does not close
                // the iterator; it already marks the iterator record done.
                while let Some(value) = runtime.iterator_next(dom, iterator, next)? {
                    if count >= (1_u64 << 53) - 1 {
                        let error =
                            runtime.range_error("Math.sumPrecise iterable exceeds maximum length");
                        return runtime.iterator_close(dom, iterator, Err(error));
                    }
                    count += 1;
                    let JsValue::Number(value) = value else {
                        return runtime.iterator_close(
                            dom,
                            iterator,
                            Err(JsError::type_error(
                                "Math.sumPrecise iterable elements must be numbers",
                            )),
                        );
                    };
                    sum.add(value);
                }
                Ok(JsValue::Number(sum.finish()))
            })
        })
    }
}

// Each finite binary64 number is an integer multiple of 2^-1074. Even the
// largest finite number uses only bits 0..=2097 of that integer. The spec's
// limit of 2^53-1 inputs bounds either unsigned accumulator below 2^2151;
// 34 limbs (2176 bits) suffice, with a fixed memory budget independent of n.
const SUM_LIMBS: usize = 34;
const FRACTION_MASK: u64 = (1_u64 << 52) - 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SumState {
    MinusZero,
    Finite,
    PlusInfinity,
    MinusInfinity,
    NaN,
}

struct PreciseSum {
    positive: [u64; SUM_LIMBS],
    negative: [u64; SUM_LIMBS],
    state: SumState,
}

impl PreciseSum {
    fn new() -> Self {
        Self {
            positive: [0; SUM_LIMBS],
            negative: [0; SUM_LIMBS],
            state: SumState::MinusZero,
        }
    }

    fn add(&mut self, value: f64) {
        use SumState::{Finite, MinusInfinity, MinusZero, NaN, PlusInfinity};
        self.state = match (self.state, value) {
            (NaN, _) => NaN,
            (_, x) if x.is_nan() => NaN,
            (PlusInfinity, f64::NEG_INFINITY) | (MinusInfinity, f64::INFINITY) => NaN,
            (_, f64::INFINITY) => PlusInfinity,
            (_, f64::NEG_INFINITY) => MinusInfinity,
            (PlusInfinity | MinusInfinity, _) => self.state,
            (MinusZero, x) if x == 0.0 && x.is_sign_negative() => MinusZero,
            _ => Finite,
        };
        if self.state != Finite || value == 0.0 {
            return;
        }
        let bits = value.to_bits();
        let exponent = ((bits >> 52) & 0x7ff) as usize;
        let significand = (bits & FRACTION_MASK) | if exponent == 0 { 0 } else { 1_u64 << 52 };
        let shift = exponent.saturating_sub(1);
        let limbs = if value.is_sign_negative() {
            &mut self.negative
        } else {
            &mut self.positive
        };
        let offset = shift % 64;
        add_word(limbs, shift / 64, significand << offset);
        if offset != 0 {
            add_word(limbs, shift / 64 + 1, significand >> (64 - offset));
        }
    }

    fn finish(mut self) -> f64 {
        use SumState::{Finite, MinusInfinity, MinusZero, NaN, PlusInfinity};
        match self.state {
            MinusZero => return -0.0,
            PlusInfinity => return f64::INFINITY,
            MinusInfinity => return f64::NEG_INFINITY,
            NaN => return f64::NAN,
            Finite => {}
        }
        let (larger, smaller, sign) =
            match self.positive.iter().rev().cmp(self.negative.iter().rev()) {
                std::cmp::Ordering::Greater => (&mut self.positive, &self.negative, 0),
                std::cmp::Ordering::Less => (&mut self.negative, &self.positive, 1_u64 << 63),
                std::cmp::Ordering::Equal => return 0.0,
            };
        let mut borrow = false;
        for (a, b) in larger.iter_mut().zip(smaller) {
            let (result, borrow_a) = a.overflowing_sub(*b);
            let (result, borrow_b) = result.overflowing_sub(u64::from(borrow));
            *a = result;
            borrow = borrow_a || borrow_b;
        }
        debug_assert!(!borrow);
        rounded_magnitude(larger, sign)
    }
}

fn add_word(limbs: &mut [u64; SUM_LIMBS], mut index: usize, mut word: u64) {
    while word != 0 {
        let (result, carry) = limbs[index].overflowing_add(word);
        limbs[index] = result;
        word = u64::from(carry);
        index += 1;
    }
}

/// Round the nonzero exact magnitude to binary64 once, ties to even.
fn rounded_magnitude(limbs: &[u64; SUM_LIMBS], sign: u64) -> f64 {
    let highest_limb = limbs
        .iter()
        .rposition(|word| *word != 0)
        .expect("nonzero magnitude");
    let mut high = highest_limb * 64 + 63 - limbs[highest_limb].leading_zeros() as usize;
    if high < 52 {
        return f64::from_bits(sign | limbs[0]); // exact subnormal
    }
    if high > 2097 {
        return f64::from_bits(sign | (0x7ff_u64 << 52));
    }
    let discard = high - 52;
    let offset = discard % 64;
    let index = discard / 64;
    let mut top = limbs[index] >> offset;
    if offset != 0 {
        top |= limbs[index + 1] << (64 - offset);
    }
    if discard != 0 {
        let guard = discard - 1;
        let guard_word = guard / 64;
        let guard_offset = guard % 64;
        let round = limbs[guard_word] & (1_u64 << guard_offset) != 0;
        let sticky = limbs[..guard_word].iter().any(|word| *word != 0)
            || limbs[guard_word] & ((1_u64 << guard_offset) - 1) != 0;
        if round && (sticky || top & 1 != 0) {
            top += 1;
            if top == 1_u64 << 53 {
                top >>= 1;
                high += 1;
            }
        }
    }
    let exponent = high - 51;
    if exponent >= 0x7ff {
        f64::from_bits(sign | (0x7ff_u64 << 52))
    } else {
        f64::from_bits(sign | ((exponent as u64) << 52) | (top & FRACTION_MASK))
    }
}
