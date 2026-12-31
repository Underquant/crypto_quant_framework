//! Exact decimal value types.
//!
//! All prices, quantities, and cash amounts use exact decimal arithmetic.
//! There is deliberately **no** `From<f64>` implementation: float conversion
//! at the PyO3 boundary must go through decimal string round-trips.

use std::fmt;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::{QuantError, Result};

/// Parse an exact decimal string without silently rounding away digits.
pub fn decimal_from_str(value: &str) -> Result<Decimal> {
    Decimal::from_str_exact(value.trim())
        .map_err(|err| QuantError::InvalidDecimal(format!("{value:?}: {err}")))
}

/// Serialize a decimal as a plain base-10 string, preserving scale.
pub fn decimal_to_string(value: Decimal) -> String {
    value.to_string()
}

macro_rules! decimal_newtype {
    ($name:ident, $label:literal) => {
        #[doc = concat!("Exact ", $label, " represented as a decimal value.")]
        #[derive(
            Clone,
            Copy,
            Debug,
            Default,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            Serialize,
            Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Decimal);

        impl $name {
            /// Wrap an existing [`Decimal`].
            #[must_use]
            pub const fn new(value: Decimal) -> Self {
                Self(value)
            }

            /// Return the underlying [`Decimal`].
            #[must_use]
            pub const fn value(self) -> Decimal {
                self.0
            }

            /// Parse from an exact decimal string.
            pub fn from_str_exact(value: &str) -> Result<Self> {
                Ok(Self(decimal_from_str(value)?))
            }

            /// Whether the value is strictly positive.
            #[must_use]
            pub fn is_positive(self) -> bool {
                self.0.is_sign_positive() && !self.0.is_zero()
            }

            /// Whether the value is negative.
            #[must_use]
            pub fn is_negative(self) -> bool {
                self.0.is_sign_negative() && !self.0.is_zero()
            }
        }

        impl FromStr for $name {
            type Err = QuantError;

            fn from_str(value: &str) -> Result<Self> {
                Self::from_str_exact(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", decimal_to_string(self.0))
            }
        }
    };
}

decimal_newtype!(Price, "price");
decimal_newtype!(Quantity, "quantity");
decimal_newtype!(Money, "monetary amount");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decimal_roundtrip_preserves_scale_and_value() {
        let price = Price::from_str_exact("41234.5600").expect("valid price");
        assert_eq!(price.value(), Decimal::from_str_exact("41234.56").unwrap());
        assert_eq!(price.to_string(), "41234.5600");
        let json = serde_json::to_string(&price).expect("serialize");
        assert_eq!(json, "\"41234.5600\"");
        assert_eq!(
            serde_json::from_str::<Price>(&json).expect("deserialize"),
            price
        );
    }

    #[test]
    fn rejects_float_noise_strings() {
        assert!(Price::from_str_exact("0.1 + 0.2").is_err());
        assert!(Quantity::from_str_exact("NaN").is_err());
    }
}
