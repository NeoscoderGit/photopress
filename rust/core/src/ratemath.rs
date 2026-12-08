//! Deterministic math for the byte-target policy (no `as`, no platform `ln`).
//!
//! Everything here uses only IEEE-754 basic operations (+, -, *, /), which are exactly
//! rounded on every device, so the chosen qualities are identical across runs and phones.

use std::f64::consts::{LN_2, SQRT_2};

const MANT_BITS: u32 = 52;
const MANT_MASK: u64 = (1 << MANT_BITS) - 1;
const EXP_BIAS: i64 = 1023;
const TWO_POW_32: f64 = 4_294_967_296.0;

/// Exact for values up to 2^53 (photo byte counts are far below); larger values round
/// deterministically.
pub fn u64_to_f64(v: u64) -> f64 {
    let hi = u32::try_from(v >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(v & 0xFFFF_FFFF).unwrap_or(u32::MAX);
    f64::from(hi) * TWO_POW_32 + f64::from(lo)
}

fn i64_to_f64(v: i64) -> f64 {
    let m = u64_to_f64(v.unsigned_abs());
    if v < 0 {
        -m
    } else {
        m
    }
}

/// Truncates toward zero. Saturates at `i64::MIN`/`i64::MAX`; NaN gives 0.
fn trunc_i64(f: f64) -> i64 {
    if f.is_nan() {
        return 0;
    }
    let bits = f.to_bits();
    let neg = bits >> 63 == 1;
    let sat = if neg { i64::MIN } else { i64::MAX };
    let biased = u32::try_from((bits >> MANT_BITS) & 0x7FF).unwrap_or(0);
    let exp = i64::from(biased) - EXP_BIAS;
    if exp < 0 {
        return 0;
    }
    if exp >= 63 {
        return sat;
    }
    let mant = (bits & MANT_MASK) | (1 << MANT_BITS);
    let shift = exp - i64::from(MANT_BITS);
    let mag = match u32::try_from(shift.unsigned_abs()) {
        Ok(s) if shift >= 0 => mant << s,
        Ok(s) => mant >> s,
        Err(_) => 0,
    };
    match i64::try_from(mag) {
        Ok(m) if neg => -m,
        Ok(m) => m,
        Err(_) => sat,
    }
}

/// Largest integer `<= f`. Saturating; NaN gives 0.
pub fn floor_i64(f: f64) -> i64 {
    let t = trunc_i64(f);
    if f < i64_to_f64(t) {
        t.saturating_sub(1)
    } else {
        t
    }
}

/// Smallest integer `>= f`. Saturating; NaN gives 0.
pub fn ceil_i64(f: f64) -> i64 {
    let t = trunc_i64(f);
    if f > i64_to_f64(t) {
        t.saturating_add(1)
    } else {
        t
    }
}

/// Natural log for finite normal `x > 0`; `None` otherwise. Range reduction by the
/// exponent bits, then the `atanh` series on `m` in `[1/sqrt2, sqrt2]`; absolute error
/// below 1e-15.
pub fn ln(x: f64) -> Option<f64> {
    if !(x.is_finite() && x > 0.0) {
        return None;
    }
    let bits = x.to_bits();
    let biased = i64::from(u32::try_from((bits >> MANT_BITS) & 0x7FF).ok()?);
    if biased == 0 {
        return None; // subnormal
    }
    let mut e = biased - EXP_BIAS;
    let mut m = f64::from_bits((bits & MANT_MASK) | (1023_u64 << MANT_BITS));
    if m > SQRT_2 {
        m /= 2.0;
        e += 1;
    }
    let z = (m - 1.0) / (m + 1.0);
    let z2 = z * z;
    let mut term = z;
    let mut sum = 0.0;
    for k in 0..16_u32 {
        sum += term / f64::from(2 * k + 1);
        term *= z2;
    }
    Some(i64_to_f64(e) * LN_2 + 2.0 * sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u64_conversion_is_exact_in_range() {
        assert_eq!(u64_to_f64(0), 0.0);
        assert_eq!(u64_to_f64(4_294_967_295), 4_294_967_295.0);
        assert_eq!(u64_to_f64(4_294_967_296), 4_294_967_296.0);
        assert_eq!(u64_to_f64(30_000), 30_000.0);
        assert_eq!(u64_to_f64((1 << 40) + 5), 1_099_511_627_781.0);
    }

    #[test]
    fn floor_and_ceil_round_correctly() {
        let cases = [
            (2.5, 2, 3),
            (-2.5, -3, -2),
            (3.0, 3, 3),
            (-3.0, -3, -3),
            (0.2, 0, 1),
            (-0.2, -1, 0),
            (0.0, 0, 0),
            (1e6 + 0.5, 1_000_000, 1_000_001),
        ];
        for (f, fl, ce) in cases {
            assert_eq!(floor_i64(f), fl, "floor {f}");
            assert_eq!(ceil_i64(f), ce, "ceil {f}");
        }
    }

    #[test]
    fn rounding_saturates_and_nan_is_zero() {
        assert_eq!(floor_i64(f64::NAN), 0);
        assert_eq!(ceil_i64(f64::NAN), 0);
        assert_eq!(floor_i64(1e300), i64::MAX);
        assert_eq!(ceil_i64(-1e300), i64::MIN);
        assert_eq!(floor_i64(f64::INFINITY), i64::MAX);
        assert_eq!(floor_i64(f64::NEG_INFINITY), i64::MIN);
    }

    #[test]
    fn ln_matches_std_closely() {
        for x in [
            1.0, 1.5, 2.0, 3.0, 0.5, 22_000.0, 29_400.0, 31_605.0, 1e-3, 1e9, 1.000_001,
        ] {
            let got = ln(x).unwrap_or(f64::NAN);
            assert!(
                (got - x.ln()).abs() < 1e-12,
                "ln({x}) = {got} vs {}",
                x.ln()
            );
        }
    }

    #[test]
    fn ln_rejects_invalid_input() {
        for x in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e-320] {
            assert_eq!(ln(x), None, "{x}");
        }
    }

    #[test]
    fn repeated_runs_are_bit_identical() {
        let run = || -> Vec<u64> {
            (1_u64..2000)
                .map(|n| ln(u64_to_f64(n * 37)).unwrap_or(0.0).to_bits())
                .collect()
        };
        assert_eq!(run(), run());
        assert_eq!(ln(2.0).map(f64::to_bits), ln(2.0).map(f64::to_bits));
    }
}
