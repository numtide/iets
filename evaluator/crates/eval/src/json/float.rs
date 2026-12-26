//! The text of a float as nlohmann/json 3.12.0 writes it. Its digits are not always the shortest ones.
//!
//! Adapted from its `to_chars.hpp`, an implementation of Grisu2. The license is MIT: see LICENSE.MIT.
//! Copyright (c) 2009 Florian Loitsch and 2013-2025 Niels Lohmann.

pub fn float_text(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_string();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value == 0.0 {
        return format!("{sign}0.0");
    }
    let (digits, exponent) = decimal_digits(value.abs());
    let digits = digits.to_string();
    let point = digits.len() as i32 + exponent;
    match point {
        -3..=0 => format!("{sign}0.{}{digits}", "0".repeat(-point as usize)),
        1..=15 if exponent < 0 => {
            let (whole, rest) = digits.split_at(point as usize);
            format!("{sign}{whole}.{rest}")
        }
        1..=15 => format!("{sign}{digits}{}.0", "0".repeat(exponent as usize)),
        _ => {
            let (first, rest) = digits.split_at(1);
            let dot = if rest.is_empty() { "" } else { "." };
            let sign_of_exponent = if point > 0 { '+' } else { '-' };
            format!("{sign}{first}{dot}{rest}e{sign_of_exponent}{:02}", (point - 1).abs())
        }
    }
}

/// Digits and their power of ten: inside the rounded interval of Grisu2, with its rule for the last digit.
fn decimal_digits(value: f64) -> (u64, i32) {
    let bits = value.to_bits();
    let biased = (bits >> 52) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let significand = if biased == 0 { fraction } else { fraction | 1 << 52 };
    let binary = biased.max(1) - 1075;
    // The lower neighbour of a power of two is only half as far, except for the smallest normal number.
    // All three values get the exponent of the upper one.
    let upper = significand * 2 + 1;
    let shift = upper.leading_zeros();
    let upper_exp = binary - 1 - shift as i32;
    let center = significand << (shift + 1);
    let lower =
        if fraction == 0 && biased > 1 { (significand * 4 - 1) << (shift - 1) } else { (significand * 2 - 1) << shift };
    // ceil(log10(2) * (-61 - e)), as the original calculates it.
    let f = -61 - upper_exp;
    let power = f * 78913 / (1 << 18) + (f > 0) as i32;
    let index = (power + 307) / 8;
    let (multiplier, cached_exp) = POWERS[index as usize];
    // Both bounds move inward by one, because the power and the product are rounded.
    let scaled = |n: u64| ((n as u128 * multiplier as u128 + (1 << 63)) >> 64) as u64;
    let high = scaled(upper << shift) - 1;
    let mut width = high - (scaled(lower) + 1);
    let mut distance = high - scaled(center);
    let scale = -(upper_exp + cached_exp + 64);
    let one = 1u64 << scale;
    let places = (high >> scale).ilog10();
    let mut unit = 10u64.pow(places) << scale;
    let mut exponent = 300 - index * 8 + places as i32;
    let (mut rest, mut digits) = (high, 0);
    loop {
        digits = digits * 10 + rest / unit;
        rest %= unit;
        if rest <= width {
            while rest < distance
                && width - rest >= unit
                && (rest + unit < distance || distance - rest > rest + unit - distance)
            {
                digits -= 1;
                rest += unit;
            }
            return (digits, exponent);
        }
        exponent -= 1;
        if unit > one {
            unit /= 10;
        } else {
            // distance <= width < rest < one <= 2^60
            rest *= 10;
            width *= 10;
            distance *= 10;
        }
    }
}

/// The nearest 64-bit significand and its exponent for 10^k, k = -300, -292, ..., 324.
const POWERS: [(u64, i32); 79] = {
    // floor(2^1093 / 10^300). The exact power lies in [low, high] * 2^exponent.
    let mut low = 0x1_56e1_fc2f_8f35_8d94_db7a_c614_u128;
    let mut high = low + 1;
    let mut exponent = -1093;
    let mut powers = [(0, 0); 79];
    let mut i = 0;
    while i < powers.len() {
        // From 97 bits to 64. Both bounds must give the same value.
        let significand = (low + (1 << 32)) >> 33;
        assert!(significand == (high + (1 << 32)) >> 33);
        powers[i] = (significand as u64, exponent + 33);
        low *= 100_000_000;
        high *= 100_000_000;
        let shift = low.ilog2() - 96;
        low >>= shift;
        high = high.div_ceil(1 << shift);
        exponent += shift as i32;
        i += 1;
    }
    powers
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts() {
        for (f, expected) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (-1.25, "-1.25"),
            (1e14, "100000000000000.0"),
            (1e15, "1e+15"),
            (123456789012345.0, "123456789012345.0"),
            (1.5e-7, "1.5e-07"),
            (0.00001, "1e-05"),
            (0.0001, "0.0001"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (-0.0, "-0.0"),
            (f64::NAN, "null"),
        ] {
            assert_eq!(float_text(f), expected);
        }
    }

    #[test]
    fn the_powers_are_those_of_the_original() {
        assert_eq!(POWERS[0], (0xAB70_FE17_C79A_C6CA, -1060));
        assert_eq!(POWERS[38], (0x9C40_0000_0000_0000, -50));
        assert_eq!(POWERS[78], (0x9E19_DB92_B4E3_1BA9, 1013));
    }
}
