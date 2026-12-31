//! Step-size precision rules, matching `core.precision.PrecisionRule` semantics.

use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use crate::decimal::{decimal_from_str, Price, Quantity};
use crate::error::{QuantError, Result};

fn checked_div(value: Decimal, step: Decimal) -> Result<Decimal> {
    value
        .checked_div(step)
        .ok_or_else(|| QuantError::Arithmetic("precision division overflow".into()))
}

fn checked_mul(value: Decimal, step: Decimal) -> Result<Decimal> {
    value
        .checked_mul(step)
        .ok_or_else(|| QuantError::Arithmetic("precision multiplication overflow".into()))
}

/// A step-size based precision rule (tick size or lot size).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrecisionRule {
    pub step: Decimal,
    pub min_value: Option<Decimal>,
    pub max_value: Option<Decimal>,
}

impl PrecisionRule {
    /// Validate `step >= 0` and `min_value <= max_value`.
    pub fn new(
        step: Decimal,
        min_value: Option<Decimal>,
        max_value: Option<Decimal>,
    ) -> Result<Self> {
        if step.is_sign_negative() {
            return Err(QuantError::InvalidPrecision(
                "step must be non-negative".into(),
            ));
        }
        if let (Some(min), Some(max)) = (min_value, max_value) {
            if min > max {
                return Err(QuantError::InvalidPrecision(
                    "min_value must not exceed max_value".into(),
                ));
            }
        }
        Ok(Self {
            step,
            min_value,
            max_value,
        })
    }

    /// Parse a rule from exact decimal strings (used by golden fixtures and PyO3).
    pub fn from_strs(step: &str, min_value: Option<&str>, max_value: Option<&str>) -> Result<Self> {
        Self::new(
            decimal_from_str(step)?,
            min_value.map(decimal_from_str).transpose()?,
            max_value.map(decimal_from_str).transpose()?,
        )
    }

    /// Round toward zero to the nearest multiple of `step` (Python `ROUND_DOWN`).
    pub fn round_down(&self, value: Decimal) -> Result<Decimal> {
        if self.step.is_zero() {
            return Ok(value);
        }
        let quotient =
            checked_div(value, self.step)?.round_dp_with_strategy(0, RoundingStrategy::ToZero);
        checked_mul(quotient, self.step)
    }

    /// Round toward +infinity to the nearest multiple of `step` (Python `ROUND_CEILING`).
    pub fn round_up(&self, value: Decimal) -> Result<Decimal> {
        if self.step.is_zero() {
            return Ok(value);
        }
        let quotient = checked_div(value, self.step)?;
        let strategy = if quotient.is_sign_negative() {
            RoundingStrategy::ToZero
        } else {
            RoundingStrategy::AwayFromZero
        };
        checked_mul(quotient.round_dp_with_strategy(0, strategy), self.step)
    }

    /// Round half away from zero to the nearest multiple of `step` (Python `ROUND_HALF_UP`).
    pub fn round_half_up(&self, value: Decimal) -> Result<Decimal> {
        if self.step.is_zero() {
            return Ok(value);
        }
        let quotient = checked_div(value, self.step)?
            .round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero);
        checked_mul(quotient, self.step)
    }

    /// Whether `value` satisfies the step size and inclusive min/max bounds.
    pub fn is_valid(&self, value: Decimal) -> Result<bool> {
        if self.min_value.is_some_and(|min| value < min) {
            return Ok(false);
        }
        if self.max_value.is_some_and(|max| value > max) {
            return Ok(false);
        }
        if self.step.is_zero() {
            return Ok(true);
        }
        let remainder = value
            .checked_rem(self.step)
            .ok_or_else(|| QuantError::Arithmetic("precision remainder overflow".into()))?;
        Ok(remainder.is_zero())
    }
}

/// Price and quantity precision for one instrument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrecisionSpec {
    pub price: PrecisionRule,
    pub quantity: PrecisionRule,
    pub min_notional: Option<Decimal>,
}

impl PrecisionSpec {
    /// Check minimum notional (`price * quantity`) when configured.
    pub fn validate_notional(&self, price: Price, quantity: Quantity) -> Result<bool> {
        match self.min_notional {
            Some(min) => {
                let notional = price
                    .value()
                    .checked_mul(quantity.value())
                    .ok_or_else(|| QuantError::Arithmetic("notional overflow".into()))?;
                Ok(notional >= min)
            }
            None => Ok(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(value: &str) -> Decimal {
        decimal_from_str(value).expect("valid decimal")
    }

    #[test]
    fn round_down_up_half_up_match_python_rounding() {
        let rule = PrecisionRule::from_strs("0.01", None, None).expect("valid rule");
        assert_eq!(rule.round_down(dec("1.239")).unwrap(), dec("1.23"));
        assert_eq!(rule.round_up(dec("1.231")).unwrap(), dec("1.24"));
        assert_eq!(rule.round_half_up(dec("1.235")).unwrap(), dec("1.24"));
        assert_eq!(rule.round_half_up(dec("-1.235")).unwrap(), dec("-1.24"));
        assert_eq!(rule.round_down(dec("-1.231")).unwrap(), dec("-1.23"));
        assert_eq!(rule.round_up(dec("-1.239")).unwrap(), dec("-1.23"));
    }

    #[test]
    fn exact_multiples_are_valid_and_unchanged() {
        let step = dec("0.0001");
        let rule = PrecisionRule::new(step, None, None).expect("valid");
        for multiplier in [0_i64, 1, 7, 12_345, 100_000] {
            let value = step * Decimal::from(multiplier);
            assert!(rule.is_valid(value).unwrap());
            assert_eq!(rule.round_down(value).unwrap(), value);
        }
    }

    #[test]
    fn min_max_bounds_are_enforced() {
        let rule = PrecisionRule::from_strs("0.001", Some("1"), Some("10")).expect("valid");
        assert!(!rule.is_valid(dec("0.5")).unwrap());
        assert!(!rule.is_valid(dec("10.5")).unwrap());
        assert!(rule.is_valid(dec("5")).unwrap());
    }

    #[test]
    fn zero_step_is_a_noop() {
        let rule = PrecisionRule::from_strs("0", None, None).expect("valid");
        assert_eq!(rule.round_down(dec("1.234567")).unwrap(), dec("1.234567"));
        assert!(rule.is_valid(dec("1.234567")).unwrap());
    }
}
