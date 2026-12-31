//! Shared ECMAScript IEEE-754 binary16 conversion for Math, `DataView` and typed arrays.

/// Round a number to the nearest IEEE 754 binary16 value, ties to even, and
/// return its 16-bit pattern (ECMA-262 `Float16Round`). A magnitude from 65520
/// up is past the halfway point to 2^16, so it rounds to infinity.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    reason = "every value here is a small integer checked against the binary16 ranges"
)]
pub(crate) fn f16_bits(value: f64) -> u16 {
    if value.is_nan() {
        return 0x7E00;
    }
    let sign: u16 = if value.is_sign_negative() { 0x8000 } else { 0 };
    let magnitude = value.abs();
    if magnitude >= 65520.0 {
        return sign | 0x7C00;
    }
    if magnitude < 2f64.powi(-14) {
        // Subnormal: the quantum is 2^-24. A mantissa that rounds up to 1024
        // is the smallest normal, and that is exactly the bit pattern 1024.
        let mantissa = (magnitude * 2f64.powi(24)).round_ties_even();
        return sign | mantissa as u16;
    }
    // Normal: the exponent is the binary64 one, and the 11-bit significand
    // rounds to ten stored bits.
    let exponent = ((magnitude.to_bits() >> 52) & 0x7FF) as i32 - 1023;
    let scaled = magnitude * 2f64.powi(10 - exponent);
    let mut significand = scaled.round_ties_even() as u32;
    let mut biased = exponent + 15;
    if significand == 2048 {
        significand = 1024;
        biased += 1;
    }
    sign | ((biased as u16) << 10) | ((significand - 1024) as u16)
}

/// The number a binary16 bit pattern denotes.
pub(crate) fn f16_value(bits: u16) -> f64 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1F);
    let significand = f64::from(bits & 0x3FF);
    let magnitude = match exponent {
        0 => significand * 2f64.powi(-24),
        31 if significand == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        _ => (1024.0 + significand) * 2f64.powi(exponent - 25),
    };
    sign * magnitude
}
