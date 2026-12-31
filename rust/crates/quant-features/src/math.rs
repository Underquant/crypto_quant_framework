//! Exact-decimal arithmetic helpers that never panic on overflow.

use std::collections::VecDeque;

use rust_decimal::Decimal;
use rust_decimal::MathematicalOps;

use crate::error::{FeatureError, Result};

/// Checked decimal addition.
pub(crate) fn add(lhs: Decimal, rhs: Decimal) -> Result<Decimal> {
    lhs.checked_add(rhs)
        .ok_or_else(|| FeatureError::Arithmetic("decimal addition overflow".into()))
}

/// Checked decimal subtraction.
pub(crate) fn sub(lhs: Decimal, rhs: Decimal) -> Result<Decimal> {
    lhs.checked_sub(rhs)
        .ok_or_else(|| FeatureError::Arithmetic("decimal subtraction overflow".into()))
}

/// Checked decimal negation.
pub(crate) fn neg(value: Decimal) -> Result<Decimal> {
    Decimal::ZERO
        .checked_sub(value)
        .ok_or_else(|| FeatureError::Arithmetic("decimal negation overflow".into()))
}

/// Checked decimal multiplication.
pub(crate) fn mul(lhs: Decimal, rhs: Decimal) -> Result<Decimal> {
    lhs.checked_mul(rhs)
        .ok_or_else(|| FeatureError::Arithmetic("decimal multiplication overflow".into()))
}

/// Checked decimal division.
pub(crate) fn div(lhs: Decimal, rhs: Decimal) -> Result<Decimal> {
    if rhs.is_zero() {
        return Err(FeatureError::Arithmetic("decimal division by zero".into()));
    }
    lhs.checked_div(rhs)
        .ok_or_else(|| FeatureError::Arithmetic("decimal division overflow".into()))
}

/// Division that maps a zero denominator to `0` (used for bounded ratios).
pub(crate) fn ratio(numerator: Decimal, denominator: Decimal) -> Result<Decimal> {
    if denominator.is_zero() {
        return Ok(Decimal::ZERO);
    }
    div(numerator, denominator)
}

/// Checked natural logarithm (defined only for strictly positive values).
pub(crate) fn checked_ln(value: Decimal) -> Result<Decimal> {
    if value <= Decimal::ZERO {
        return Err(FeatureError::Arithmetic(
            "ln requires a strictly positive value".into(),
        ));
    }
    // `MathematicalOps` is implemented for Decimal; checked_ln returns None on domain error.
    value
        .checked_ln()
        .ok_or_else(|| FeatureError::Arithmetic("ln domain error".into()))
}

/// Checked square root (defined only for non-negative values).
pub(crate) fn checked_sqrt(value: Decimal) -> Result<Decimal> {
    if value < Decimal::ZERO {
        return Err(FeatureError::Arithmetic(
            "sqrt requires a non-negative value".into(),
        ));
    }
    value
        .sqrt()
        .ok_or_else(|| FeatureError::Arithmetic("sqrt domain error".into()))
}

/// Pearson correlation over a rolling window of `(leader_return, follower_return)` pairs.
///
/// Returns `0` when fewer than three pairs exist or either side has zero variance.
/// The result is clamped to `[-1, 1]` to absorb final-digit decimal rounding.
pub(crate) fn pearson(pairs: &VecDeque<(Decimal, Decimal)>) -> Result<Decimal> {
    let count = pairs.len();
    if count < 3 {
        return Ok(Decimal::ZERO);
    }
    let n = Decimal::from(count as u64);
    let mut sx = Decimal::ZERO;
    let mut sy = Decimal::ZERO;
    let mut sxy = Decimal::ZERO;
    let mut sxx = Decimal::ZERO;
    let mut syy = Decimal::ZERO;
    for &(x, y) in pairs {
        sx = add(sx, x)?;
        sy = add(sy, y)?;
        sxy = add(sxy, mul(x, y)?)?;
        sxx = add(sxx, mul(x, x)?)?;
        syy = add(syy, mul(y, y)?)?;
    }
    let numerator = sub(mul(n, sxy)?, mul(sx, sy)?)?;
    let var_x = sub(mul(n, sxx)?, mul(sx, sx)?)?;
    let var_y = sub(mul(n, syy)?, mul(sy, sy)?)?;
    if var_x <= Decimal::ZERO || var_y <= Decimal::ZERO {
        return Ok(Decimal::ZERO);
    }
    let denominator = checked_sqrt(mul(var_x, var_y)?)?;
    if denominator.is_zero() {
        return Ok(Decimal::ZERO);
    }
    let correlation = div(numerator, denominator)?;
    let one = Decimal::ONE;
    let minus_one = -Decimal::ONE;
    Ok(correlation.clamp(minus_one, one))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_handles_zero_denominator() {
        assert_eq!(ratio(Decimal::ONE, Decimal::ZERO).unwrap(), Decimal::ZERO);
        assert_eq!(
            ratio(Decimal::from(3), Decimal::from(4)).unwrap(),
            Decimal::from_str_exact("0.75").unwrap()
        );
    }

    #[test]
    fn ln_and_sqrt_match_domains() {
        assert_eq!(checked_sqrt(Decimal::from(4)).unwrap(), Decimal::from(2));
        assert!(checked_sqrt(Decimal::from(-1)).is_err());
        let ln_one = checked_ln(Decimal::ONE).unwrap();
        assert!(ln_one.abs() < Decimal::from_str_exact("0.0000000001").unwrap());
        assert!(checked_ln(Decimal::ZERO).is_err());
    }

    #[test]
    fn pearson_requires_three_pairs_and_detects_perfect_correlation() {
        let mut pairs = VecDeque::new();
        assert_eq!(pearson(&pairs).unwrap(), Decimal::ZERO);
        pairs.push_back((Decimal::ONE, Decimal::ONE));
        pairs.push_back((Decimal::from(2), Decimal::from(2)));
        assert_eq!(pearson(&pairs).unwrap(), Decimal::ZERO);
        pairs.push_back((Decimal::from(3), Decimal::from(3)));
        let corr = pearson(&pairs).unwrap();
        assert!((corr - Decimal::ONE).abs() < Decimal::from_str_exact("0.00000001").unwrap());
    }
}
