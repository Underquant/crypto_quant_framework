//! Checked `Decimal` helpers used throughout the engine.
//!
//! Every arithmetic operation in the backtest engine goes through these helpers so an
//! overflow or division by zero surfaces as [`BacktestError::Arithmetic`] instead of a
//! panic. No floating point is used for account/PnL calculations.

use rust_decimal::Decimal;

use crate::error::{BacktestError, Result};

/// Checked addition.
pub(crate) fn add(left: Decimal, right: Decimal) -> Result<Decimal> {
    left.checked_add(right)
        .ok_or_else(|| BacktestError::Arithmetic("decimal addition overflow".into()))
}

/// Checked subtraction.
pub(crate) fn sub(left: Decimal, right: Decimal) -> Result<Decimal> {
    left.checked_sub(right)
        .ok_or_else(|| BacktestError::Arithmetic("decimal subtraction overflow".into()))
}

/// Checked multiplication.
pub(crate) fn mul(left: Decimal, right: Decimal) -> Result<Decimal> {
    left.checked_mul(right)
        .ok_or_else(|| BacktestError::Arithmetic("decimal multiplication overflow".into()))
}

/// Checked division (returns an error when `right` is zero).
pub(crate) fn div(left: Decimal, right: Decimal) -> Result<Decimal> {
    if right.is_zero() {
        return Err(BacktestError::Arithmetic("division by zero".into()));
    }
    left.checked_div(right)
        .ok_or_else(|| BacktestError::Arithmetic("decimal division overflow".into()))
}

/// Checked negation.
pub(crate) fn neg(value: Decimal) -> Result<Decimal> {
    Decimal::ZERO
        .checked_sub(value)
        .ok_or_else(|| BacktestError::Arithmetic("decimal negation overflow".into()))
}

/// Absolute value via checked negation for negatives.
pub(crate) fn abs(value: Decimal) -> Result<Decimal> {
    if value.is_sign_negative() {
        neg(value)
    } else {
        Ok(value)
    }
}

/// `value * bps / 10_000` evaluated in the same left-to-right order as the Python
/// baseline (`(value * bps) / 10000`) with exact decimal arithmetic.
pub(crate) fn bps_of(value: Decimal, bps: Decimal) -> Result<Decimal> {
    let scaled = mul(value, bps)?;
    div(scaled, Decimal::from(10_000_u32))
}

/// Convert an `f64` to `Decimal` via its shortest decimal string representation,
/// matching Python's `Decimal(str(value))` round-trip used by the baseline metrics.
pub(crate) fn decimal_from_f64(value: f64) -> Result<Decimal> {
    if !value.is_finite() {
        return Err(BacktestError::Arithmetic(format!(
            "non-finite float cannot be converted to decimal: {value}"
        )));
    }
    let text = value.to_string();
    text.parse::<Decimal>()
        .map_err(|error| BacktestError::Arithmetic(format!("invalid decimal {text:?}: {error}")))
}
