//! Locale-independent ECMA-402 `FormatNumericToString` rounding.
//!
//! Coefficients remain decimal digit strings. In particular, rounding increments
//! and half-even decisions never use binary floating point or a bounded integer
//! representation of the whole magnitude.
use super::unit_format::Decimal;
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Ceil,
    Floor,
    Expand,
    Trunc,
    HalfCeil,
    HalfFloor,
    HalfExpand,
    HalfTrunc,
    HalfEven,
}

impl Mode {
    pub(super) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "ceil" => Self::Ceil,
            "floor" => Self::Floor,
            "expand" => Self::Expand,
            "trunc" => Self::Trunc,
            "halfCeil" => Self::HalfCeil,
            "halfFloor" => Self::HalfFloor,
            "halfExpand" => Self::HalfExpand,
            "halfTrunc" => Self::HalfTrunc,
            "halfEven" => Self::HalfEven,
            _ => return None,
        })
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Ceil => "ceil",
            Self::Floor => "floor",
            Self::Expand => "expand",
            Self::Trunc => "trunc",
            Self::HalfCeil => "halfCeil",
            Self::HalfFloor => "halfFloor",
            Self::HalfExpand => "halfExpand",
            Self::HalfTrunc => "halfTrunc",
            Self::HalfEven => "halfEven",
        }
    }

    fn round_up(self, negative: bool, half: Ordering, odd: bool) -> bool {
        match self {
            Self::Ceil => !negative,
            Self::Floor => negative,
            Self::Expand => true,
            Self::Trunc => false,
            _ => match half {
                Ordering::Less => false,
                Ordering::Greater => true,
                Ordering::Equal => match self {
                    Self::HalfCeil => !negative,
                    Self::HalfFloor => negative,
                    Self::HalfExpand => true,
                    Self::HalfTrunc => false,
                    Self::HalfEven => odd,
                    _ => unreachable!(),
                },
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    Auto,
    More,
    Less,
}

impl Priority {
    pub(super) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "auto" => Self::Auto,
            "morePrecision" => Self::More,
            "lessPrecision" => Self::Less,
            _ => return None,
        })
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::More => "morePrecision",
            Self::Less => "lessPrecision",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Digits {
    pub(super) minimum_integer: u8,
    pub(super) fraction: Option<(u8, u8)>,
    pub(super) significant: Option<(u8, u8)>,
    pub(super) increment: u16,
    pub(super) mode: Mode,
    pub(super) priority: Priority,
    pub(super) strip_if_integer: bool,
}

impl Digits {
    pub(super) fn fraction_only(min: u8, max: u8) -> Self {
        Self {
            minimum_integer: 1,
            fraction: Some((min, max)),
            significant: None,
            increment: 1,
            mode: Mode::HalfExpand,
            priority: Priority::Auto,
            strip_if_integer: false,
        }
    }

    pub(super) fn round(self, value: &Decimal) -> Decimal {
        let fraction = self.fraction.map(|(min, max)| {
            let mut rounded = round_quantum(value, i32::from(max), self.increment, self.mode);
            trim_fraction(&mut rounded.fraction, usize::from(min));
            (rounded, -i32::from(max))
        });
        let significant = self.significant.map(|(min, max)| {
            let exponent = decimal_exponent(value);
            let scale = i32::from(max) - 1 - exponent;
            let mut rounded = round_quantum(value, scale, 1, self.mode);
            // The upper candidate can carry into the next power of ten.
            let exponent = decimal_exponent(&rounded);
            let max_fraction = (i32::from(max) - 1 - exponent).max(0) as usize;
            let min_fraction = (i32::from(min) - 1 - exponent).max(0) as usize;
            rounded.fraction.truncate(max_fraction);
            trim_fraction(&mut rounded.fraction, min_fraction);
            (rounded, exponent - i32::from(max) + 1)
        });
        let mut rounded = match (fraction, significant) {
            (Some((fixed, fm)), Some((precision, pm))) => {
                let fixed_is_more = fm < pm;
                if (self.priority == Priority::More && fixed_is_more)
                    || (self.priority == Priority::Less && !fixed_is_more)
                {
                    fixed
                } else {
                    precision
                }
            }
            (Some((fixed, _)), None) => fixed,
            (None, Some((precision, _))) => precision,
            (None, None) => unreachable!("resolved rounding type"),
        };
        if self.strip_if_integer && rounded.fraction.bytes().all(|digit| digit == b'0') {
            rounded.fraction.clear();
        }
        rounded
    }
}

fn trim_fraction(fraction: &mut String, minimum: usize) {
    while fraction.len() > minimum && fraction.ends_with('0') {
        fraction.pop();
    }
    fraction.extend(std::iter::repeat_n(
        '0',
        minimum.saturating_sub(fraction.len()),
    ));
}

/// Floor(log10(abs(x))), with zero assigned exponent zero as in `ToRawPrecision`.
pub(super) fn decimal_exponent(value: &Decimal) -> i32 {
    if value.integer != "0" {
        i32::try_from(value.integer.len()).expect("bounded decimal") - 1
    } else if let Some(first) = value.fraction.bytes().position(|digit| digit != b'0') {
        -i32::try_from(first).expect("bounded decimal") - 1
    } else {
        0
    }
}

fn coefficient_to_decimal(coefficient: &str, scale: i32, negative: bool) -> Decimal {
    let coefficient = coefficient.trim_start_matches('0');
    let coefficient = if coefficient.is_empty() {
        "0"
    } else {
        coefficient
    };
    let (integer, fraction) = if scale <= 0 {
        let integer = if coefficient == "0" {
            "0".to_owned()
        } else {
            format!("{coefficient}{}", "0".repeat(scale.unsigned_abs() as usize))
        };
        (integer, String::new())
    } else {
        let scale = scale as usize;
        if coefficient.len() <= scale {
            (
                "0".to_owned(),
                format!("{}{coefficient}", "0".repeat(scale - coefficient.len())),
            )
        } else {
            let split = coefficient.len() - scale;
            (
                coefficient[..split].to_owned(),
                coefficient[split..].to_owned(),
            )
        }
    };
    Decimal {
        integer,
        fraction,
        negative,
    }
}

/// Multiply a decimal value by 10^exponent, with no binary64 conversion.
pub(super) fn shift(value: &Decimal, exponent: i32) -> Decimal {
    coefficient_to_decimal(
        &format!("{}{}", value.integer, value.fraction),
        i32::try_from(value.fraction.len()).expect("bounded decimal") - exponent,
        value.negative,
    )
}

/// Adjust an arbitrary-size nonnegative integer by a small signed amount.
/// The caller ensures a negative adjustment never exceeds the coefficient.
fn adjust(coefficient: &mut Vec<u8>, mut delta: i32) {
    for digit in coefficient.iter_mut().rev() {
        if delta == 0 {
            break;
        }
        let value = i32::from(*digit - b'0') + delta;
        *digit = b'0' + u8::try_from(value.rem_euclid(10)).expect("one decimal digit");
        delta = value.div_euclid(10);
    }
    debug_assert!(delta >= 0);
    if delta > 0 {
        let mut prefix = delta.to_string().into_bytes();
        prefix.append(coefficient);
        *coefficient = prefix;
    }
}

/// Round against a lattice of increment * 10^(-scale). Coefficient mod
/// 2*increment contains both the exact integer remainder and the parity of
/// the lower lattice point, regardless of the number of input digits.
fn round_quantum(value: &Decimal, scale: i32, increment: u16, mode: Mode) -> Decimal {
    let digits = format!("{}{}", value.integer, value.fraction);
    let point = i32::try_from(value.integer.len()).expect("bounded decimal") + scale;
    let (mut coefficient, tail) = if point <= 0 {
        (
            b"0".to_vec(),
            format!("{}{}", "0".repeat(point.unsigned_abs() as usize), digits),
        )
    } else {
        let point = point as usize;
        if point >= digits.len() {
            let mut coefficient = digits.into_bytes();
            coefficient.extend(std::iter::repeat_n(b'0', point - coefficient.len()));
            (coefficient, String::new())
        } else {
            (
                digits.as_bytes()[..point].to_vec(),
                digits[point..].to_owned(),
            )
        }
    };

    let increment = u32::from(increment);
    let modulo = coefficient.iter().fold(0u32, |rem, digit| {
        (rem * 10 + u32::from(*digit - b'0')) % (2 * increment)
    });
    let remainder = modulo % increment;
    let tail_nonzero = tail.bytes().any(|digit| digit != b'0');
    if remainder != 0 || tail_nonzero {
        // Compare 2*(remainder + fractional tail) with the increment.
        // If the integer comparison is one below, the first discarded
        // decimal digit determines whether the tail crosses one half.
        let twice = remainder * 2;
        let half = if twice > increment || twice == increment && tail_nonzero {
            Ordering::Greater
        } else if twice == increment {
            Ordering::Equal
        } else if twice + 1 == increment {
            match tail.as_bytes().first().copied().unwrap_or(b'0').cmp(&b'5') {
                Ordering::Equal if tail.as_bytes()[1..].iter().any(|digit| *digit != b'0') => {
                    Ordering::Greater
                }
                order => order,
            }
        } else {
            Ordering::Less
        };
        let up = mode.round_up(value.negative, half, modulo >= increment);
        let delta = if up {
            i32::try_from(increment - remainder).expect("bounded increment")
        } else {
            -i32::try_from(remainder).expect("bounded increment")
        };
        adjust(&mut coefficient, delta);
    }
    coefficient_to_decimal(
        std::str::from_utf8(&coefficient).expect("ASCII decimal"),
        scale,
        value.negative,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(value: &str, options: Digits) -> String {
        let result = options.round(&Decimal::parse(value).unwrap());
        format!(
            "{}{}{}{}",
            if result.negative { "-" } else { "" },
            result.integer,
            if result.fraction.is_empty() { "" } else { "." },
            result.fraction,
        )
    }

    #[test]
    fn exact_quantum_rounding_modes_and_half_even_parity() {
        let mut digits = Digits::fraction_only(2, 2);
        digits.increment = 5;
        let cases = [
            (Mode::Ceil, "1.05", "-1.00"),
            (Mode::Floor, "1.00", "-1.05"),
            (Mode::Expand, "1.05", "-1.05"),
            (Mode::Trunc, "1.00", "-1.00"),
            (Mode::HalfCeil, "1.05", "-1.00"),
            (Mode::HalfFloor, "1.00", "-1.05"),
            (Mode::HalfExpand, "1.05", "-1.05"),
            (Mode::HalfTrunc, "1.00", "-1.00"),
            (Mode::HalfEven, "1.00", "-1.00"),
        ];
        for (mode, positive, negative) in cases {
            digits.mode = mode;
            assert_eq!(format("1.025", digits), positive);
            assert_eq!(format("-1.025", digits), negative);
        }
        digits.mode = Mode::HalfEven;
        assert_eq!(format("1.075", digits), "1.10");
        assert_eq!(format("1.025000000000000000001", digits), "1.05");
        assert_eq!(
            format("999999999999999999999999999999.975", digits),
            "1000000000000000000000000000000.00"
        );
        assert_eq!(format("-0.001", digits), "-0.00");
    }

    #[test]
    fn significant_rounding_carry_and_priority() {
        let mut digits = Digits::fraction_only(2, 2);
        digits.fraction = None;
        digits.significant = Some((3, 3));
        assert_eq!(format("999.9", digits), "1000");
        assert_eq!(format("0.009999", digits), "0.0100");
        assert_eq!(format("0", digits), "0.00");
        digits.significant = Some((1, 2));
        assert_eq!(format("999.9", digits), "1000");
        assert_eq!(format("0.000001234", digits), "0.0000012");
        digits.fraction = Some((2, 2));
        digits.priority = Priority::More;
        assert_eq!(format("1.234", digits), "1.23");
        digits.priority = Priority::Less;
        assert_eq!(format("1.234", digits), "1.2");
        digits.significant = Some((3, 3));
        digits.priority = Priority::More;
        assert_eq!(format("1", digits), "1.00");
        digits.strip_if_integer = true;
        assert_eq!(format("-1", digits), "-1");
    }
}
