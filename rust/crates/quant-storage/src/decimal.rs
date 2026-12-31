//! Exact conversion between `rust_decimal::Decimal` and Arrow
//! `Decimal128(38, 18)` scaled integers.
//!
//! Storage keeps 18 fractional digits. Conversion is exact: values with more
//! than 18 significant fractional digits are rejected with
//! [`StorageError::UnsupportedDecimalPrecision`] instead of being rounded, and
//! values whose scaled magnitude reaches `10^38` are rejected with
//! [`StorageError::DecimalOverflow`].

use rust_decimal::Decimal;

use crate::error::{Result, StorageError};

/// Arrow decimal precision used by every decimal column.
pub const DECIMAL_PRECISION: u8 = 38;
/// Arrow decimal scale used by every decimal column.
pub const DECIMAL_SCALE: i8 = 18;

/// Number of fractional digits supported for storage.
const MAX_STORAGE_SCALE: u32 = DECIMAL_SCALE as u32;
/// `10^18`, the multiplier that lifts a scale-18 decimal to an integer.
const SCALE_FACTOR: i128 = 1_000_000_000_000_000_000;
/// Exclusive upper bound on the scaled magnitude: `10^38` (fits in `i128`).
const MAX_ABS_SCALED: i128 = 100_000_000_000_000_000_000_000_000_000_000_000_000;

/// Convert a decimal into an `i128` scaled by `10^18` for `Decimal128(38, 18)`.
///
/// The value is normalized first so that trailing zeros do not count towards
/// the fractional precision (`42000.5000` is stored exactly as `42000.5`).
/// Rounding never happens: any non-zero digit beyond the 18th fractional
/// position is an error.
///
/// # Errors
///
/// - [`StorageError::UnsupportedDecimalPrecision`] when the normalized scale
///   exceeds 18.
/// - [`StorageError::DecimalOverflow`] when `|value| * 10^18 >= 10^38`.
pub fn decimal_to_storage(value: Decimal) -> Result<i128> {
    let normalized = value.normalize();
    let scale = normalized.scale();
    if scale > MAX_STORAGE_SCALE {
        return Err(StorageError::UnsupportedDecimalPrecision {
            value: value.to_string(),
            scale,
            max_scale: DECIMAL_SCALE as u8,
        });
    }
    let factor = 10_i128.pow(MAX_STORAGE_SCALE - scale);
    let scaled =
        normalized
            .mantissa()
            .checked_mul(factor)
            .ok_or_else(|| StorageError::DecimalOverflow {
                value: value.to_string(),
                precision: DECIMAL_PRECISION,
                scale: DECIMAL_SCALE,
            })?;
    let magnitude = scaled
        .checked_abs()
        .ok_or_else(|| StorageError::DecimalOverflow {
            value: value.to_string(),
            precision: DECIMAL_PRECISION,
            scale: DECIMAL_SCALE,
        })?;
    if magnitude >= MAX_ABS_SCALED {
        return Err(StorageError::DecimalOverflow {
            value: value.to_string(),
            precision: DECIMAL_PRECISION,
            scale: DECIMAL_SCALE,
        });
    }
    Ok(scaled)
}

/// Convert a `Decimal128(38, 18)` scaled integer back into a [`Decimal`].
///
/// # Errors
///
/// - [`StorageError::DecimalOverflow`] when the magnitude does not fit the
///   96-bit mantissa of `rust_decimal::Decimal` at scale 18.
pub fn decimal_from_storage(scaled: i128) -> Result<Decimal> {
    Decimal::try_from_i128_with_scale(scaled, MAX_STORAGE_SCALE).map_err(|_| {
        StorageError::DecimalOverflow {
            value: format!("{scaled}e-18"),
            precision: DECIMAL_PRECISION,
            scale: DECIMAL_SCALE,
        }
    })
}

/// The `10^18` scale factor as an `i128` (exposed for tests and tooling).
#[must_use]
pub const fn scale_factor() -> i128 {
    SCALE_FACTOR
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_core::decimal_from_str;

    fn dec(value: &str) -> Decimal {
        decimal_from_str(value).expect("valid decimal literal")
    }

    #[test]
    fn exact_values_roundtrip() {
        for text in [
            "42000.50",
            "0.0123",
            "0.0001",
            "-0.0003",
            "12345.678",
            "0",
            "1",
            "-1",
            "79228162514.264337593543950335",
            "-0.000000000000000001",
        ] {
            let value = dec(text);
            let scaled = decimal_to_storage(value).expect("fits Decimal128(38,18)");
            let back = decimal_from_storage(scaled).expect("fits Decimal");
            assert_eq!(back, value, "roundtrip {text}");
        }
    }

    #[test]
    fn scaled_representation_is_scale_18() {
        assert_eq!(decimal_to_storage(dec("1")).expect("ok"), SCALE_FACTOR);
        assert_eq!(
            decimal_to_storage(dec("42000.50")).expect("ok"),
            42_000_500_000_000_000_000_000
        );
        assert_eq!(
            decimal_to_storage(dec("-0.0003")).expect("ok"),
            -300_000_000_000_000
        );
    }

    #[test]
    fn trailing_zeros_beyond_18_are_normalized_away() {
        let value = dec("0.0000000000000000010000"); // 22 decimals, 19 significant
        let scaled = decimal_to_storage(value).expect("normalizes to scale 18");
        assert_eq!(scaled, 1);
        assert_eq!(decimal_from_storage(scaled).expect("back"), value);
    }

    #[test]
    fn more_than_18_significant_fractional_digits_is_rejected() {
        let value = dec("0.0000000000000000001"); // 1e-19, scale 19
        match decimal_to_storage(value) {
            Err(StorageError::UnsupportedDecimalPrecision { scale, .. }) => assert_eq!(scale, 19),
            other => panic!("expected UnsupportedDecimalPrecision, got {other:?}"),
        }
    }

    #[test]
    fn values_at_or_above_10_pow_38_are_rejected() {
        let too_large = dec("100000000000000000000"); // 10^20 -> scaled 10^38
        assert!(matches!(
            decimal_to_storage(too_large),
            Err(StorageError::DecimalOverflow { .. })
        ));
        let just_below = dec("99999999999999999999"); // 10^20 - 1 -> scaled 10^38 - 10^18
        assert_eq!(
            decimal_to_storage(just_below).expect("fits Decimal128(38,18)"),
            MAX_ABS_SCALED - SCALE_FACTOR
        );
    }

    #[test]
    fn storage_values_beyond_decimal_mantissa_fail_to_decode() {
        // 10^38 - 1 does not fit rust_decimal's 96-bit mantissa at scale 18.
        assert!(matches!(
            decimal_from_storage(MAX_ABS_SCALED - 1),
            Err(StorageError::DecimalOverflow { .. })
        ));
    }
}
